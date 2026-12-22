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
mod journal;
mod osa103;
mod osa_sdr_proto;
mod osa_sdr;
mod pocsag;
mod rtl;
mod util;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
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

pub(crate) struct RxStatus {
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
    /// предусилитель приёма 14 дБ (есть только у ОСА103)
    preamp: AtomicBool,
    /// анализатор антенны (режим АА для ОСА103): последний готовый свип и признак свежести
    aa: Mutex<Option<serde_json::Value>>,
    aa_at: Mutex<Option<std::time::Instant>>,
    /// счётчики ADS-B: по ним видно, что разбор идёт и что слышно
    adsb_preambles: AtomicU64,
    adsb_crc: AtomicU64,
    adsb_aircraft: AtomicU64,
    /// утилита приёмника: один декодер или ADS-B, живёт на сервере независимо
    /// от открытых вкладок. Своя у каждого приёмника.
    util: Arc<util::UtilStateCell>,
    /// таблица бортов этого приёмника (у каждого своя — сравнение антенн)
    table: AircraftTable,
    /// поток квадратуры 16-битный (ОСА103): 4 байта на пару вместо 2
    iq16: AtomicBool,
}

impl Default for RxStatus {
    fn default() -> Self {
        Self {
            center_hz: AtomicU32::new(0),
            rate_hz: AtomicU32::new(0),
            freq_min: AtomicU32::new(0),
            freq_max: AtomicU32::new(0),
            alive: AtomicBool::new(false),
            device: Mutex::new(String::new()),
            last_error: Mutex::new(String::new()),
            wanted_hz: AtomicU32::new(0),
            preamp: AtomicBool::new(true),
            aa: Mutex::new(None),
            aa_at: Mutex::new(None),
            adsb_preambles: AtomicU64::new(0),
            adsb_crc: AtomicU64::new(0),
            adsb_aircraft: AtomicU64::new(0),
            util: Arc::new(util::UtilStateCell::default()),
            table: Arc::new(Mutex::new(std::collections::HashMap::new())),
            iq16: AtomicBool::new(false),
        }
    }
}

/// Ступени дискретизации, из которых можно выбрать. На нестандартной
/// ставке (её мог выставить прошлый клиент или настройки) клиент берёт
/// ближайшую: иначе кнопка зума шлёт туда, куда свисток не умеет.
const RATE_STEPS: [u32; 9] = [
    2_400_000, 2_048_000, 1_920_000, 1_536_000, 1_200_000, 1_024_000, 900_001, 300_000, 250_000,
];

impl RxStatus {
    /// Наибольшая разумная ставка для свистка: не выше штатных 2,4 Мвыб/с
    /// и не ниже 250 квыб/с. Значение вне — обрезаем и говорим об этом.
    fn clamp_rate(&self, hz: u32) -> u32 {
        let rate = if hz.clamp(250_000, 3_200_000) != hz {
            hz.clamp(250_000, 3_200_000)
        } else {
            hz
        };
        // если ставка ровно совпадает со ступенью из лестницы — оставляем,
        // иначе подбираем ближайшую, чтобы зум не упал в «дыру» драйвера
        if RATE_STEPS.contains(&rate) {
            return rate;
        }
        RATE_STEPS
            .iter()
            .copied()
            .min_by_key(|s| (*s as i64 - rate as i64).abs())
            .unwrap_or(rate)
    }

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
    /// последняя частота, выбранная слушателем. Переживает перезапуск
    /// сервера: service перезапускает процесс по SIGTERM, а не по Ctrl-C,
    /// и сохранённое здесь возвращается при старте
    tuned_hz: Arc<AtomicU32>,
    /// чем источник: rtl, soapy или osa (ОСА103)
    backend: String,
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
    heard: HeardLog,
    journal: Arc<journal::Journal>,
    config: Arc<Mutex<config::AppConfig>>,
}

/// Запись живого потока в файл по кнопке — чтобы потом разбирать на столе,
/// а не гадать по картинке.
mod rec {
    use std::fs::File;
    use std::io::Write;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Mutex, OnceLock};

    /// Что именно пишем: поток IQ, кадры панорамы или звук.
    #[derive(Clone, Copy)]
    pub enum Kind { Iq, Spec, Audio }

    static UNTIL: AtomicI64 = AtomicI64::new(0);
    static IQ: OnceLock<Mutex<Option<File>>> = OnceLock::new();
    static SPEC: OnceLock<Mutex<Option<File>>> = OnceLock::new();
    static AUDIO: OnceLock<Mutex<Option<File>>> = OnceLock::new();

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn slot(k: Kind) -> &'static Mutex<Option<File>> {
        match k {
            Kind::Iq => IQ.get_or_init(|| Mutex::new(None)),
            Kind::Spec => SPEC.get_or_init(|| Mutex::new(None)),
            Kind::Audio => AUDIO.get_or_init(|| Mutex::new(None)),
        }
    }

    /// Начать запись всех трёх потоков. Длительность ограничена 300 с.
    pub fn start(seconds: i64) -> std::io::Result<Vec<String>> {
        let stamp = now();
        let mut paths = Vec::new();
        for (k, name) in [(Kind::Iq, "iq"), (Kind::Spec, "spec"), (Kind::Audio, "audio")] {
            let path = format!("/tmp/prisma-{name}-{stamp}.bin");
            let f = File::create(&path)?;
            *slot(k).lock().unwrap() = Some(f);
            paths.push(path);
        }
        UNTIL.store(stamp + seconds.clamp(1, 300), Ordering::Relaxed);
        Ok(paths)
    }

    pub fn active() -> bool {
        UNTIL.load(Ordering::Relaxed) > now()
    }

    /// Пишем с длиной впереди — так же, как устроен дамп потока IQ.
    pub fn write(k: Kind, bytes: &[u8]) {
        if !active() {
            return;
        }
        if let Ok(mut g) = slot(k).lock() {
            if let Some(f) = g.as_mut() {
                let _ = f.write_all(&(bytes.len() as u32).to_le_bytes());
                let _ = f.write_all(bytes);
            }
        }
    }
}

enum Cmd {
    Center(u32),
    Gain(f64),
    /// смена частоты дискретизации: для зума, чтобы бины ложились плотнее
    Rate(u32),
    /// питание антенны по кабелю (bias tee) на RTL-SDR
    BiasTee(bool),
    /// анализатор антенны на ОСА103: запустить свип / стоп
    AaSweep(bool),
    /// предусилитель ОСА103, 14 дБ
    Preamp(bool),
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
    /// чем приёмник: rtl, soapy, osa (ОСА103)
    backend: String,
    /// у ОСА103 своя фиксированная ставка: зум на ней не работает
    fixed_rate: bool,
    /// утилита приёмника: декодер (aprs/pocsag/ft8) или adsb, плюс частота, на которой она слушает
    util: util::UtilState,
    /// предусилитель 14 дБ: есть только у ОСА103
    preamp: Option<bool>,
}

#[derive(Deserialize)]
struct TuneIn {
    center_hz: Option<u32>,
    gain_db: Option<f64>,
    receiver: Option<u8>,
    /// предусилитель ОСА103
    preamp: Option<bool>,
}

/// Аккуратная остановка по SIGTERM/SIGINT: service шлёт SIGTERM при
/// перезапуске, и нужно успеть погасить дочерний rtl_sdr, иначе интерфейс
/// USB остаётся занятым и следующий запуск не может его забрать.
async fn shutdown_signal() {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    stop_sources();
    // даём дочерним процессам время выйти по SIGTERM
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

/// Все запущенные rtl_sdr/rx_sdr: их надо честно остановить при выходе.
static SOURCES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn register_source(pid: u32) {
    if let Ok(mut l) = SOURCES.lock() {
        l.push(pid);
    }
}

fn stop_sources() {
    if let Ok(mut l) = SOURCES.lock() {
        for pid in l.drain(..) {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
    }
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

    // Слоты приёмников — по настройкам (prismasdr.json), а не по порядку
    // найденных приборов. Иначе после передёргивания USB пропавший RTL сдвигал
    // ОСА на чужой слот (или наоборот), и вкладка показывала не тот прибор.
    // Устройство привязывается к слоту своей настройкой backend и только
    // перечисляется; само подключение/ожидание делает поток слота.
    let osa_slots = settings.receivers.iter().filter(|r| r.backend == "osa").count();
    let osa_present = osa_slots > 0 && osa103::present();
    let rtl_found = rtl::devices();
    info!(
        "приборы: RTL-SDR {} шт., ОСА103 {}",
        rtl_found.len(),
        if osa_present { "на шине" } else { "нет на шине" }
    );
    for (i, d) in rtl_found.iter().enumerate() {
        info!("найден RTL-SDR #{i}: {} {}", d.name, d.serial);
    }
    if osa_present {
        let (name, serial) = osa103::usb_strings().unwrap_or(("OSA103".to_string(), String::new()));
        info!("найдена ОСА103: {} {}", name, serial);
    }
    let demo_env = std::env::var("PRISMA_DEMO").ok();
    // демо включается либо переменной окружения, либо настройкой из админки
    let demo = demo_env.is_some() || settings.demo;
    DEMO_ON.store(demo, Ordering::Relaxed);

    let (frames, _) = broadcast::channel::<Arc<Vec<u8>>>(32);
    let (ac_tx, _) = broadcast::channel::<Arc<String>>(16);
    let table: AircraftTable = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let heard: HeardLog = Arc::new(Mutex::new(Vec::new()));
    let journal = Arc::new(journal::Journal::new("logs"));
    let mut receivers = Vec::new();

    // По приёмнику на каждое найденное устройство; без приборов — один демо.
    // в демо можно попросить несколько источников: PRISMA_DEMO=3
    let demo_count = demo_env
        .as_deref()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    // Что показывать: слоты из настроек (их привязка к прибору не зависит от
    // того, что воткнуто сейчас). Если настроек нет вовсе (пустой конфиг) —
    // столько демо-источников, сколько просили.
    let count = if settings.receivers.is_empty() { demo_count } else { settings.receivers.len() };
    // где мы стояли в прошлый раз: файл рядом с настройками
    let tuned_path = config::AppConfig::tuned_path();
    let tuned_saved: Vec<u32> = std::fs::read_to_string(&tuned_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    for slot in 0..count {
        // буфер поглубже: ОСА отдаёт порции по 1 КБ ~100 раз/с, а слушатель
        // разбирает звук асинхронно — 32 сообщения ≈ 0,3 с слишком мало
        let (iq_tx, _) = broadcast::channel::<Arc<Vec<u8>>>(256);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();
        let tuned_hz = Arc::new(AtomicU32::new(
            tuned_saved.get(slot).copied().unwrap_or(0),
        ));

        let rx_cfg = settings
            .receivers
            .get(slot)
            .cloned()
            .unwrap_or_default();
        let rx_cfg_backend = rx_cfg.backend.clone();
        // Слот привязан к прибору настройкой backend: osa — ОСА103, иначе
        // RTL-SDR/Soapy. Не подключён сейчас — поток слота сам ждёт появления.
        let info = if rx_cfg_backend == "osa" {
            // индекс ОСА среди FTDI-устройств (Osa::open индексирует по
            // 0403:6001); имя/серийник — из sysfs, если прибор на шине
            let (name, serial) = osa103::usb_strings().unwrap_or(("OSA103".to_string(), String::new()));
            Some(rtl::DeviceInfo {
                index: settings.receivers.iter().take(slot).filter(|r| r.backend == "osa").count() as u32,
                name,
                serial,
            })
        } else {
            // RTL/Soapy: номер прибора в списке libusb (у одного RTL — 0);
            // слот живёт и без прибора, поток сам ждёт появления
            Some(rtl::DeviceInfo { index: 0, name: String::new(), serial: String::new() })
        };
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
            let tuned_hz = tuned_hz.clone();
            let journal = journal.clone();
            std::thread::spawn(move || {
                run_receiver(
                    id, info, demo, rx_cfg, status, frames, iq, table, ac_tx, cmd_rx,
                    tuned_hz, journal,
                )
            });
        }
        // утилита приёмника (декодер или ADS-B) — отдельным потоком на iq-канал
        {
            util::spawn(
                iq_tx.clone(),
                status.util.clone(),
                util::UtilSink {
                    id,
                    text_tx: ac_tx.clone(),
                    journal: journal.clone(),
                    table: status.table.clone(),
                    status: status.clone(),
                },
            );
        }

        receivers.push(Rx {
            id,
            name,
            status,
            iq: iq_tx,
            cmd: cmd_tx,
            tuned_hz,
            backend: rx_cfg_backend.clone(),
        });
    }

    let app_state = App {
        frames,
        aircraft: ac_tx,
        receivers: Arc::new(receivers),
        heard: heard.clone(),
        journal,
        config: Arc::new(Mutex::new(settings)),
    };

    let app = Router::new()
        .route("/api/status", get(api_status))
        .route("/api/tune", post(api_tune))
        .route("/api/aircraft", get(api_aircraft))
        .route("/api/heard", get(api_heard))
        .route("/api/presets", get(api_presets))
        .route("/api/where", get(api_where))
        .route("/api/aa", post(api_aa))
        .route("/api/aa", get(api_aa_state))
        .route("/api/journal/months", get(api_journal_months))
        .route("/api/journal", get(api_journal))
        .route("/api/admin/config", get(api_admin_get).post(api_admin_set))
        .route("/api/admin/state", get(api_admin_state))
        .route("/ws", get(ws_handler))
        // страница прибора: /d/0, /d/1 — своё соединение и своё состояние
        .route("/d/:n", get(page_for_device))
        // общий слой: приборы и журнал с фильтром по прибору
        .route("/shared", get(shared_page))
        .route("/api/record", get(api_record))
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
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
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
                backend: rx.backend.clone(),
                fixed_rate: rx.backend == "osa",
                util: st.util.get(),
                preamp: if rx.backend == "osa" {
                    Some(st.preamp.load(Ordering::Relaxed))
                } else {
                    None
                },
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
        if nc.bias_tee != oc.bias_tee {
            let _ = rx.cmd.send(Cmd::BiasTee(nc.bias_tee));
        }
        // у ОСА103 ставка жёстко задана протоколом (fixed_rate): смена поля ничего не меняет
        if nc.backend != "osa" && (nc.rate_hz != oc.rate_hz || nc.ppm != oc.ppm) {
            need_restart = true;
        }
    }

    *app.config.lock().unwrap() = new_cfg;
    Json(serde_json::json!({
        "ok": true,
        "restart_needed": need_restart,
        "reason": if need_restart {
            "частота дискретизации и поправка частоты применятся после перезапуска сервера"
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
    for rx in app.receivers.iter() {
        let table = rx.status.table.lock().unwrap();
        for (ac, seen) in table.values() {
            list.push(serde_json::json!({
                "kind": "aircraft",
                "receiver": rx.id,
                "id": ac.callsign.clone().unwrap_or_else(|| ac.icao.clone()),
                "icao": ac.icao,
                "freq_hz": 1_090_000_000u32,
                "lat": ac.lat,
                "lon": ac.lon,
                "alt_ft": ac.alt_ft,
                "text": ac.callsign,
                "age_s": seen.elapsed().as_secs(),
            }));
        }
    }
    Json(list)
}

/// Запись одного события в журнал приёма. Слишком частые повторы гасим.
#[allow(clippy::too_many_arguments)]
fn journal_event(
    app: &App,
    kind: &str,
    rx: u8,
    freq_hz: u32,
    id: String,
    text: String,
    lat: Option<f64>,
    lon: Option<f64>,
    alt_ft: Option<i32>,
    speed_kt: Option<f64>,
    heading: Option<f64>,
) {
    let ev = journal::Event {
        ts: now_ts(),
        kind: kind.to_string(),
        rx,
        freq_hz,
        id,
        text,
        lat,
        lon,
        alt_ft,
        speed_kt,
        heading,
    };
    app.journal.append(ev);
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn api_journal_months(State(app): State<App>) -> impl IntoResponse {
    Json(app.journal.months())
}

#[derive(Deserialize)]
struct JournalQuery {
    month: Option<String>,
    kind: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
}

async fn api_journal(State(app): State<App>, Query(q): Query<JournalQuery>) -> impl IntoResponse {
    let month = q
        .month
        .unwrap_or_else(|| journal::Journal::month_now(now_ts()));
    let events = app
        .journal
        .events(&month, q.kind.as_deref(), q.q.as_deref(), q.limit.unwrap_or(500).min(5000));
    Json(serde_json::json!({ "month": month, "events": events }))
}

async fn api_presets(State(app): State<App>) -> impl IntoResponse {
    let cfg = app.config.lock().unwrap();
    Json(cfg.presets.clone())
}

/// Анализатор антенны на ОСА103: поставить свип или остановить.
/// {"on": true|false, "receiver": n}
async fn api_aa(State(app): State<App>, Json(req): Json<serde_json::Value>) -> impl IntoResponse {
    let id = req.get("receiver").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
    let Some(rx) = app.receivers.iter().find(|r| r.id == id) else {
        return Json(serde_json::json!({ "ok": false, "reason": "нет такого приёмника" }));
    };
    if rx.backend != "osa" {
        return Json(serde_json::json!({ "ok": false, "reason": "анализатор антенны есть только у ОСА103" }));
    }
    let on = req.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
    let _ = rx.cmd.send(Cmd::AaSweep(on));
    Json(serde_json::json!({ "ok": true, "on": on }))
}

/// Последний свип анализатора антенны (для опроса страницей).
async fn api_aa_state(State(app): State<App>, Query(q): Query<std::collections::HashMap<String, String>>) -> impl IntoResponse {
    let id: u8 = q.get("receiver").and_then(|v| v.parse().ok()).unwrap_or(0);
    let Some(rx) = app.receivers.iter().find(|r| r.id == id) else {
        return Json(serde_json::json!({ "ok": false, "available": false }));
    };
    if rx.backend != "osa" {
        return Json(serde_json::json!({ "ok": true, "available": false }));
    }
    let data = rx.status.aa.lock().unwrap().clone();
    let age = rx.status.aa_at.lock().unwrap().map(|t| t.elapsed().as_secs());
    Json(serde_json::json!({ "ok": true, "available": true, "age_s": age, "sweep": data }))
}

async fn api_where(State(app): State<App>) -> impl IntoResponse {
    let cfg = app.config.lock().unwrap().clone();
    Json(serde_json::json!({ "lat": cfg.lat, "lon": cfg.lon, "theme": cfg.theme }))
}

async fn api_aircraft(
    State(app): State<App>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    // receiver=N — борта только этого приёмника (у каждого своя таблица:
    // так видно, какая антенна лучше ловит); без параметра — все приёмники
    let want: Option<u8> = q.get("receiver").and_then(|v| v.parse().ok());
    let mut list: Vec<Aircraft> = Vec::new();
    for rx in app.receivers.iter() {
        if matches!(want, Some(w) if w != rx.id) {
            continue;
        }
        let table = rx.status.table.lock().unwrap();
        for (ac, seen) in table.values() {
            let mut ac = ac.clone();
            ac.age_s = seen.elapsed().as_secs();
            list.push(ac);
        }
    }
    Json(list)
}

async fn api_tune(State(app): State<App>, Json(req): Json<TuneIn>) -> impl IntoResponse {
    // Прибор обязателен: с несколькими устройствами молчаливое «нулевое по
    // умолчанию» означало бы настройку не того приёмника.
    let Some(id) = req.receiver else {
        return Json(serde_json::json!({ "ok": false, "reason": "не указан приёмник" }));
    };
    let Some(rx) = app.receivers.iter().find(|r| r.id == id) else {
        return Json(serde_json::json!({ "ok": false, "reason": "нет такого приёмника" }));
    };
    if let Some(on) = req.preamp {
        if rx.backend != "osa" {
            return Json(serde_json::json!({ "ok": false, "reason": "у этого приёмника нет предусилителя" }));
        }
        let _ = rx.cmd.send(Cmd::Preamp(on));
        return Json(serde_json::json!({ "ok": true, "preamp": on }));
    }
    if let Some(hz) = req.center_hz {
        if let Err(reason) = rx.status.check_freq(hz) {
            return Json(serde_json::json!({ "ok": false, "reason": reason }));
        }
        *rx.status.last_error.lock().unwrap() = String::new();
        rx.tuned_hz.store(hz, Ordering::Relaxed);
        save_tuned(&hz, rx.id);
        info!("настройка по HTTP: {:.3} МГц", hz as f64 / 1e6);
        let _ = rx.cmd.send(Cmd::Center(hz));

        // Ответ «ок» без проверки скрывал отказ тюнера от интерфейса.
        // до шести секунд: сюда же укладывается переоткрытие устройства,
        // которым мы лечим отказ тюнера. Если прибор сейчас не на шине,
        // не ждём — настройка применится, когда он вернётся.
        if !rx.status.alive.load(Ordering::Relaxed) {
            return Json(serde_json::json!({ "ok": true, "pending": true }));
        }
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let got = rx.status.center_hz.load(Ordering::Relaxed);
            if (got as i64 - hz as i64).abs() <= 1000 {
                return Json(serde_json::json!({ "ok": true, "center_hz": got }));
            }
            if !rx.status.alive.load(Ordering::Relaxed) {
                return Json(serde_json::json!({ "ok": true, "pending": true }));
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

/// Запись потока по кнопке: /api/record?seconds=20
async fn api_record(Query(q): Query<std::collections::HashMap<String, String>>) -> impl IntoResponse {
    let secs = q.get("seconds").and_then(|v| v.parse::<i64>().ok()).unwrap_or(20);
    match rec::start(secs) {
        Ok(paths) => axum::Json(serde_json::json!({"ok": true, "files": paths, "seconds": secs})).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                   axum::Json(serde_json::json!({"ok": false, "error": e.to_string()}))).into_response(),
    }
}

/// Общий слой: список приборов и журнал. Потоков IQ тут нет — только сводка,
/// поэтому он не смешивается с приборами.
async fn shared_page() -> impl IntoResponse {
    match tokio::fs::read_to_string("web/shared.html").await {
        Ok(body) => axum::response::Html(body).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("нет web/shared.html: {e}")).into_response(),
    }
}

/// Страница конкретного прибора: тот же интерфейс, но соединение и состояние
/// привязаны к номеру в адресе.
async fn page_for_device(axum::extract::Path(_n): axum::extract::Path<usize>) -> impl IntoResponse {
    match tokio::fs::read_to_string("web/index.html").await {
        Ok(body) => axum::response::Html(body).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("нет web/index.html: {e}")).into_response(),
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(q): Query<std::collections::HashMap<String, String>>,
    State(app): State<App>,
) -> impl IntoResponse {
    // Прибор задаётся адресом страницы и параметром соединения: у каждого
    // приёмника своё веб-соединение, и чужие кадры в него не попадают.
    let dev = q.get("dev").and_then(|v| v.parse::<usize>().ok());
    ws.on_upgrade(move |socket| ws_loop(socket, app, dev))
}

/// Сообщения основного цикла websocket аудио-потоку (он считает демодуляцию
/// в своём потоке, чтобы не тормозить чтение USB).
enum AudioCmd {
    /// включить и подготовиться к приёму потока приёмника (канал заново)
    Reset(Arc<RxStatus>, tokio::sync::broadcast::Receiver<Arc<Vec<u8>>>),
    /// выключить звук (сервер ничего не шлёт, IQ не копится)
    Off,
    Mode(audio::Mode),
    Offset(f32),
    Passband(f32, f32, usize),
}

/// Запуск аудио-потока связи. Возвращает канал команд, канал готовых
/// звуковых кадров (для отправки в сокет) и join-очередь остановки.
fn spawn_audio_worker(
    status: Arc<RxStatus>,
    rx: tokio::sync::broadcast::Receiver<Arc<Vec<u8>>>,
) -> (std::sync::mpsc::Sender<AudioCmd>, tokio::sync::mpsc::Receiver<Vec<u8>>) {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<AudioCmd>();
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || run_audio_worker(status, rx, cmd_rx, out_tx));
    (cmd_tx, out_rx)
}

/// Аудио-поток: читает IQ из broadcast-канала приёмника, демодулирует и
/// шлёт готовые звуковые кадры (960 отсчётов) в `out`. Тормозить чтение USB
/// ему нельзя — поэтому это отдельный поток, а не ветка `select!` в ws_loop.
fn run_audio_worker(
    mut status: Arc<RxStatus>,
    mut rx: tokio::sync::broadcast::Receiver<Arc<Vec<u8>>>,
    cmd_rx: std::sync::mpsc::Receiver<AudioCmd>,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
) {
    let mut chan: Option<audio::Channel> = None;
    let mut offset_hz = 0.0f32;
    let mut mode = audio::Mode::Usb;
    let mut waiting: Vec<f32> = Vec::new();
    let mut stat_in: u64 = 0;
    let mut stat_lag: u64 = 0;
    let mut stat_bytes: u64 = 0;
    let mut stat_at = std::time::Instant::now();
    let mut band_low = -1200.0f32;
    let mut band_high = 1200.0f32;
    let mut band_taps = 127usize;
    let mut produced: Vec<f32> = Vec::new();
    let mut rate = status.rate_hz.load(Ordering::Relaxed);
    let mut prev_rate = rate;
    let mut on = false;
    let build = |mode: audio::Mode, offset_hz: f32, rate: u32, band_low: f32, band_high: f32, band_taps: usize, status: &RxStatus| {
        let mut ch = audio::Channel::new(mode, offset_hz, rate as f32);
        ch.set_passband(band_low, band_high, band_taps);
        // поток ОСА103 16-битный, RTL-SDR и демо — 8-битный
        ch.set_iq16(status.iq16.load(Ordering::Relaxed));
        ch
    };
    loop {
        // команды от ws_loop (неблокирующе)
        while let Ok(c) = cmd_rx.try_recv() {
            match c {
                AudioCmd::Reset(st, r) => {
                    status = st;
                    rx = r;
                    rate = status.rate_hz.load(Ordering::Relaxed);
                    prev_rate = rate;
                    chan = None;
                    waiting.clear();
                    on = true;
                }
                AudioCmd::Off => {
                    on = false;
                    chan = None;
                    waiting.clear();
                }
                AudioCmd::Mode(m) => {
                    let rebuilt = chan.is_some() && m != mode;
                    mode = m;
                    // фильтр второй ступени зашит под полосу прежнего вида
                    // модуляции — при смене вида собираем канал заново
                    if rebuilt {
                        chan = None;
                        waiting.clear();
                    }
                }
                AudioCmd::Offset(o) => {
                    offset_hz = o;
                    if let Some(ch) = chan.as_mut() {
                        // частота у ОСА103 измерена не точно — передаём её же,
                        // чтобы гетеродин пересчитался под фактическую ставку
                        ch.set_offset(offset_hz, rate as f32);
                    }
                }
                AudioCmd::Passband(lo, hi, taps) => {
                    band_low = lo;
                    band_high = hi;
                    band_taps = taps;
                    if let Some(ch) = chan.as_mut() {
                        ch.set_passband(band_low, band_high, band_taps);
                    }
                }
            }
        }
        // ws_loop закрылся — канал команд закрыт, поток выходит
        if cmd_rx.try_recv().is_err() && out.is_closed() {
            return;
        }
        if !on {
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        let bytes = match rx.try_recv() {
            Ok(b) => { stat_in += 1; stat_bytes += b.len() as u64; b }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => { stat_lag += n as u64; continue; }
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        // поток приёмника оборвался (watchdog перезагрузит прибор) — старые
        // отсчёты в канале не держим, иначе после паузы звук «jumps»
        if !status.alive.load(Ordering::Relaxed) {
            waiting.clear();
            chan = None;
        }
        if stat_at.elapsed() >= std::time::Duration::from_secs(5) {
            let dt = stat_at.elapsed().as_secs_f64();
            info!(
                "звук {}: порций {stat_in} ({:.0} квыб/с комплексных), пропущено {stat_lag}",
                status.device.lock().unwrap(),
                stat_bytes as f64 / 4.0 / dt / 1000.0
            );
            stat_in = 0; stat_lag = 0; stat_bytes = 0; stat_at = std::time::Instant::now();
        }
        let r = status.rate_hz.load(Ordering::Relaxed);
        if r != rate {
            // у ОСА103 ставка плавает на ходу (54…56 квыб/с): гетеродин
            // подстраиваем без разрыва звука, а при скачке > 200 Гц
            // пересобираем канал с фильтрами от нуля
            // ставка гуляет на проценты от замера к замеру; пересборка канала
            // на каждый такой скачок рвала звук — ждём изменения в десять раз
            // больше прежнего порога
            let jump = (r as i64 - prev_rate as i64).abs() > 1500;
            rate = r;
            prev_rate = r;
            if jump {
                chan = None;
            } else if let Some(ch) = chan.as_mut() {
                ch.set_sample_rate(rate as f32);
            }
        }
        if chan.is_none() {
            waiting.clear();
            chan = Some(build(mode, offset_hz, rate, band_low, band_high, band_taps, &status));
        }
        produced.clear();
        if let Some(ch) = chan.as_mut() {
            ch.process(&bytes, &mut produced);
        }
        waiting.extend_from_slice(&produced);
        while waiting.len() >= 960 {
            let samples: Vec<f32> = waiting.drain(..960).collect();
            let center = status.center_hz.load(Ordering::Relaxed);
            let frame = audio::pack_audio(center, &samples);
            rec::write(rec::Kind::Audio, &frame);
            if out.try_send(frame).is_err() {
                // клиент не успевает забирать — кадр выбрасываем, не копим
                break;
            }
        }
    }
}

async fn ws_loop(mut socket: WebSocket, app: App, dev: Option<usize>) {
    let mut frames = app.frames.subscribe();
    let mut ac_rx = app.aircraft.subscribe();
    // Прибор берём из адреса страницы. Если его нет — первый живой: нулевым
    // может оказаться отключённый RTL, и тогда звук шёл бы из тишины, хотя
    // панорама приходит общим потоком.
    let mut selected: usize = match dev {
        Some(d) if d < app.receivers.len() => d,
        _ => (0..app.receivers.len())
            .find(|i| app.receivers[*i].status.alive.load(Ordering::Relaxed))
            .unwrap_or(0),
    };
    // Звук считается в отдельном потоке (см. run_audio_worker): демодуляция
    // 55,2 → 48 квыб/с в асинхронном цикле занимает по ~2 мс на порцию и
    // тормозит чтение USB (замер: 36 квыб/с вместо 55,6). IQ идут в поток
    // через mpsc, готовые звуковые кадры приходят обратно по `audio_out`.
    let (audio_cmd, mut audio_out) =
        spawn_audio_worker(app.receivers[selected].status.clone(), app.receivers[selected].iq.subscribe());

    loop {
        tokio::select! {
            frame = frames.recv() => match frame {
                Ok(bytes) => {
                    // кадр несёт номер прибора во втором байте: чужие не шлём,
                    // иначе в одной вкладке смешиваются два приёмника
                    if bytes.len() > 1 && bytes[1] as usize != selected {
                        continue;
                    }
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

            frame = audio_out.recv() => match frame {
                Some(bytes) => {
                    if socket.send(Message::Binary(bytes.into())).await.is_err() {
                        break;
                    }
                }
                None => break,
            },

            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };

                    // выбор приёмника меняет источник и звука, и крупного водопада
                    if let Some(id) = v.get("select").and_then(|s| s.as_u64()) {
                        let idx = id as usize;
                        if idx < app.receivers.len() && idx != selected {
                            selected = idx;
                            let _ = audio_cmd.send(AudioCmd::Reset(
                                app.receivers[selected].status.clone(),
                                app.receivers[selected].iq.subscribe(),
                            ));
                        }
                        continue;
                    }

                    match v.get("cmd").and_then(|c| c.as_str()) {
                        Some("audio") => {
                            let on = v.get("on").and_then(|b| b.as_bool()).unwrap_or(true);
                            if !on {
                                let _ = audio_cmd.send(AudioCmd::Off);
                            } else {
                                let _ = audio_cmd.send(AudioCmd::Reset(
                                    app.receivers[selected].status.clone(),
                                    app.receivers[selected].iq.subscribe(),
                                ));
                            }
                            if let Some(m) = v.get("mode").and_then(|m| m.as_str()) {
                                let _ = audio_cmd.send(AudioCmd::Mode(audio::Mode::from_str(m)));
                            }
                            if let Some(o) = v.get("offset_hz").and_then(|o| o.as_f64()) {
                                let _ = audio_cmd.send(AudioCmd::Offset(o as f32));
                            }
                        }
                        Some("util") => {
                            // Утилита приёмника: декодер (aprs/pocsag/ft8) или ADS-B.
                            // Живёт на сервере у приёмника, не зависит от вкладки.
                            // Поля: receiver (id приёмника), kind, on, freq_hz (абс. частота, Гц).
                            let rid = v.get("receiver").and_then(|x| x.as_u64()).unwrap_or(app.receivers[selected].id as u64) as u8;
                            let Some(rx) = app.receivers.iter().find(|r| r.id == rid) else { continue };
                            let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("none");
                            let on = v.get("on").and_then(|b| b.as_bool()).unwrap_or(true);
                            let center = rx.status.center_hz.load(Ordering::Relaxed);
                            let rate = rx.status.rate_hz.load(Ordering::Relaxed);
                            let mut reply = serde_json::json!({"cmd": "util", "receiver": rid, "ok": true});
                            if !on || kind == "none" {
                                rx.status.util.set(util::UtilState::default());
                                info!("приёмник #{rid}: утилита выключена");
                                reply["util"] = serde_json::json!({"kind": "none", "freq_hz": 0});
                            } else if let Some(k) = util::UtilKind::parse(kind) {
                                // частота утилиты: для ADS-B всегда 1090 МГц
                                let mut freq = if k == util::UtilKind::Adsb {
                                    util::ADSB_FREQ_HZ
                                } else {
                                    v.get("freq_hz").and_then(|f| f.as_u64()).map(|f| f as u32)
                                        .unwrap_or(center)
                                };
                                if k == util::UtilKind::Adsb {
                                    let off = (center as i64 - util::ADSB_FREQ_HZ as i64).abs();
                                    if off > util::ADSB_HALF_BAND_HZ || rate < util::ADSB_MIN_RATE {
                                        reply["ok"] = serde_json::json!(false);
                                        reply["reason"] = serde_json::json!(
                                            "ADS-B работает на 1090 МГц при широкой полосе: перестройте приёмник на 1090 МГц (полоса ≥ 2 МГц)"
                                        );
                                        let _ = socket.send(Message::Text(reply.to_string().into())).await;
                                        continue;
                                    }
                                } else if freq == 0 {
                                    freq = center;
                                }
                                rx.status.util.set(util::UtilState { kind: k, freq_hz: freq });
                                info!(
                                    "приёмник #{rid}: утилита {} включена на {:.3} МГц",
                                    k.as_str(), freq as f64 / 1e6
                                );
                                reply["util"] = serde_json::json!({"kind": k.as_str(), "freq_hz": freq});
                            }
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        Some("rate") => {
                            if let Some(hz) = v.get("hz").and_then(|x| x.as_u64()) {
                                // ставка не из лестницы: подбираем ближайшую.
                                // Иначе свисток выдаёт неожидаемое (и картинка
                                // скачет непредсказуемо)
                                let rate = app.receivers[selected].status.clamp_rate(hz as u32);
                                let _ = app.receivers[selected].cmd.send(Cmd::Rate(rate));
                            }
                        }
                        Some("filter") => {
                            let l = v.get("low_hz").and_then(|x| x.as_f64()).unwrap_or(-1200.0) as f32;
                            let h = v.get("high_hz").and_then(|x| x.as_f64()).unwrap_or(1200.0) as f32;
                            let t = v.get("taps").and_then(|x| x.as_u64()).unwrap_or(127).clamp(31, 511) as usize;
                            let _ = audio_cmd.send(AudioCmd::Passband(l, h, t));
                            info!(
                                "полоса пропускания: {:.0}…{:.0} Гц, спад {} отводов",
                                l, h, t
                            );
                        }
                        Some("tune") => {
                            if let Some(hz) = v.get("center_hz").and_then(|h| h.as_u64()) {
                                let hz = hz as u32;
                                let rx = &app.receivers[selected];
                                match rx.status.check_freq(hz) {
                                    Ok(()) => {
                                        info!("настройка из интерфейса: {:.3} МГц", hz as f64 / 1e6);
                                        rx.tuned_hz.store(hz, Ordering::Relaxed);
                                        save_tuned(&hz, rx.id);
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

/// Команда запуска rtl_sdr с закрытыми унаследованными дескрипторами.
/// Без этого дочерний процесс держит открытыми каждый клиентский сокет и
/// другие ФД сервера: при рестарте rtl_sdr под старой сессией видит занятый
/// порт, а пул дескрипторов сервера утекает до fork.
fn rtl_sdr_command() -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("rtl_sdr");
    unsafe {
        cmd.pre_exec(|| {
            // 3 — стандартный поток ошибок, остальное закрываем
            for fd in 0..64 {
                if fd > 2 {
                    libc::close(fd);
                }
            }
            // дальше — редкие дескрипторы (сокеты клиентов, файлы)
            for fd in 64..4096 {
                libc::close(fd);
            }
            Ok(())
        });
    }
    cmd
}

/// Запуск rtl_sdr отдельной программой и чтение потока с её выхода.
///
/// Так делает OpenWebRX+: драйвер живёт в своём процессе. Перестройка —
/// перезапуск процесса, поэтому зависшее состояние тюнера не переезжает.
/// Любой SDR через SoapySDR: rx_sdr отдаёт те же беззнаковые IQ, что и rtl_sdr.
///
/// ОСА103 в режиме SDR (приёмник, backend "osa"): протокол снят с ExtIO_Osa.dll 3.10
/// (src/osa_sdr.rs и src/osa103.rs). Прибор поднимается целиком нами: FTDI 3 Мбит/с,
/// bitbang-заливка битстрима ПЛИС из DLL, команда `a5 00 00`, ожидание ответа
/// `5a 02`, затем стартовый кадр `a2`, 8 таблиц DSP `05` и кадр частоты `4a`.
/// Поток — квадратурные пары (I, Q) i16 LE, до 65 000 выборок/с (панорама ±32,5 кГц);
/// в Призму идут 8-битной квадратурой без знака (с вычетом средней частоты) — дальше всё как у RTL-SDR.
fn run_osa(
    id: u8,
    info: rtl::DeviceInfo,
    cfg: config::RxConfig,
    status: Arc<RxStatus>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering as O;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    let osa = osa103::Osa::open(info.index as usize).map_err(|e| anyhow::anyhow!(e))?;
    info!("приёмник #{id}: ОСА103 {} (USB #{})", info.serial, info.index);
    *status.device.lock().unwrap() = format!("ОСА103 {}", info.serial).trim().to_string();
    status.freq_min.store(osa103::FREQ_MIN_HZ, O::Relaxed);
    status.freq_max.store(osa103::FREQ_MAX_HZ, O::Relaxed);

    let mut center = {
        let want = status.wanted_hz.load(O::Relaxed);
        if want > 0 {
            want
        } else if cfg.center_hz > 0 {
            cfg.center_hz
        } else {
            14_074_000
        }
    };
    status.center_hz.store(center, O::Relaxed);
    // Прибор шлёт кадры по 512 пар; ставка реального сигнала — 65 104 отсчёта/с
    // (512 пар × 127.15 кадров/с), ниже она уточняется по замерам потока.
    status.rate_hz.store(osa103::SAMPLE_RATE, O::Relaxed);
    // поток квадратуры 16-битный (I i16 LE, Q i16 LE на пару): ОСА103 отдаёт
    // 14-битный АЦП, и старший байт 8-битного среза съедал SNR до 2,5 дБ
    status.iq16.store(true, O::Relaxed);

    // Подъём прибора по ExtIO_Osa.dll: OpenHW → StartHW (битстрим) → a5 00 00 → 5a 02.
    osa.ftdi_prepare_openhw().map_err(|e| anyhow::anyhow!(e))?;
    let t_fw = Instant::now();
    osa.start_sdr(osa_sdr::FPGA_FW).map_err(|e| anyhow::anyhow!(e))?;
    osa.write_raw(&[0xa5, 0x00, 0x00]).map_err(|e| anyhow::anyhow!(e))?;
    // Кадр типа 0x04 — режим анализатора. В SDR-режиме его не шлём: именно он
    // оставлял прибор на вещественном потоке вместо пар I/Q.
    let sdr_mode0 = std::env::var("PRISMA_OSA_OLDINIT").is_err();
    if !sdr_mode0 {
        osa.send_body(&osa_sdr::pack(&osa_sdr::mode_body(center))).map_err(|e| anyhow::anyhow!(e))?;
    }
    info!("приёмник #{id}: ОСА103: битстрим ПЛИС залит за {:.2} с, ждём ответа прибора", t_fw.elapsed().as_secs_f32());

    let mut stream = osa_sdr::SampleStream::new();
    let mut raw = vec![0u8; 8192];
    let wait_until = Instant::now() + Duration::from_secs(5);
    while stream.info.is_none() {
        if Instant::now() > wait_until {
            status.alive.store(false, O::Relaxed);
            return Err(anyhow::anyhow!("ОСА103 не ответил на запуск (нет кадра 5a 02)"));
        }
        // Заодно принимаем команды, пока ждём ответ
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::Center(hz) => {
                    status.wanted_hz.store(hz, O::Relaxed);
                    center = hz;
                }
                _ => {}
            }
        }
        let (n, timed_out) = osa.read_chunk(&mut raw, 50).map_err(|e| anyhow::anyhow!(e))?;
        if timed_out || n == 0 {
            continue;
        }
        stream.push_packet(&raw[..n]);
        let _ = stream.drain_samples();
    }
    let dinfo = stream.info.clone().unwrap();
    info!(
        "приёмник #{id}: ОСА103 на связи: версия ПЛИС 0x{:02x}, флаги 0x{:02x}",
        dinfo.version, dinfo.flags
    );

    // Запуск SDR-режима: кадр конфигурации типа 0x03 и восемь таблиц типа 0x01.
    // Без таблиц прибор поток не начинает; без кадра 0x03 он остаётся в режиме
    // анализатора и отдаёт вещественный поток вместо пар I/Q (этим мы и мучились).
    // Старый путь с кадром типа 0x04 остаётся под PRISMA_OSA_OLDINIT=1.
    let sdr_mode = std::env::var("PRISMA_OSA_OLDINIT").is_err();
    let mut preamp_on = false;
    if sdr_mode {
        osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(center as f64, preamp_on)))
            .map_err(|e| anyhow::anyhow!(e))?;
        for block in 0..8 {
            std::thread::sleep(Duration::from_millis(1));
            osa.send_body(&osa_sdr::pack(&osa_sdr_proto::ramp_body(block)))
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        info!("приёмник #{id}: ОСА103 — отправлен кадр SDR-режима (0x03) и 8 таблиц");
    } else {
        // Стартовые кадры HDSDR/ExtIO: a2 (режим анализатора), 8 таблиц DSP.
        osa.send_body(&osa_sdr::pack(&osa_sdr::start_body_with(false))).map_err(|e| anyhow::anyhow!(e))?;
        for slot in 0..8 {
            std::thread::sleep(Duration::from_millis(1));
            osa.send_body(&osa_sdr::table_body(slot)).map_err(|e| anyhow::anyhow!(e))?;
        }
        osa.set_freq_sdr(center).map_err(|e| anyhow::anyhow!(e))?;
    }

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
    spectrum.set_iq16(true);
    // Окно БПФ в 16-битной квадратуре: 4 байта на пару (I i16 LE, Q i16 LE)
    let mut iq_accum: Vec<u8> = Vec::with_capacity(FFT_BINS * 4 * 2);
    let (mut dc_i, mut dc_q) = (0.0f32, 0.0f32);
    let mut last_data = Instant::now();
    let mut last_stat = Instant::now();
    let mut last_nudge = Instant::now() - Duration::from_secs(10);
    let mut light_tries = 0u32;
    let mut last_frame_sent = Instant::now() - Duration::from_millis(100);
    let mut total_bytes = 0u64;
    let mut frames_tx = 0u64;
    // для статистики за интервал: разница с прошлым отчётом
    let mut last_samples = stream.samples;
    let mut last_frames = stream.frames_seen;
    let mut last_tel = stream.telemetry_seen;
    let mut pending_center: Option<u32> = None;
    let mut pending_preamp: Option<bool> = None;
    let mut raw_rms = 0.0f64;
    let mut last_apply = Instant::now() - Duration::from_secs(1);
    status.alive.store(true, O::Relaxed);
    // Замер реальной частоты потока за первые секунды после старта:
    // прибор сам решает, с какой частотой слать (паспортно 65 104 отсчёта/с,
    // на живом приборе видели 50–65 тыс., цифра плавает от запуска к запуску),
    // поэтому держим небольшую буферизацию и по замерам уточняем ставку.
    // Иначе панорама на неверной шкале разъезжается по частоте, а гетеродин
    // звука идёт не на той частоте.
    let mut measure_win: Option<Instant> = None;
    let mut measure_pairs: u64 = 0;
    let mut total_pairs: u64 = 0;
    let mut rate_measured = false;
    let mut rate_last = Instant::now();
    let mut rate_pairs_last: u64 = 0;
    let mut cur_rate: Option<u32> = Some(osa103::SAMPLE_RATE);
    let mut rate_logged = false;
    let mut pending: Vec<i16> = Vec::new();
    // накопленный до замера ставки буфер (1,5 с) уходит в звук одной порцией.
    // Прибор отдаёт пары (I, Q) с одним вещественным отсчётом в обеих
    // компонентах; osa_sdr::real_to_iq восстанавливает вещественный сигнал
    // (главная ось ковариации I,Q) и делает из него односторонний
    // аналитический сигнал 0–30 кГц — иначе зеркало и гребёнка на панораме.
    let mut osa_state = osa_sdr::RealState::default();
    info!("приёмник #{id}: ОСА103 SDR: центр {center} Гц, поток {:.1} квыб/с (±{:.1} кГц панорамы)", osa103::SAMPLE_RATE as f64 / 1000.0, osa103::SAMPLE_RATE as f64 / 2000.0);

    let outcome = loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::Center(hz) => pending_center = Some(hz),
                Cmd::Preamp(on) => {
                    let set = if sdr_mode {
                        preamp_on = on;
                        osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(
                            center as f64,
                            on,
                        )))
                    } else {
                        osa.set_preamp(on)
                    };
                    match set {
                        Ok(()) => {
                            status.preamp.store(on, O::Relaxed);
                            info!("приёмник #{id}: предусилитель {}", if on { "включён" } else { "выключен" });
                        }
                        Err(e) => warn!("приёмник #{id}: предусилитель не переключился: {e}"),
                    }
                }
                Cmd::Gain(_) | Cmd::Rate(_) | Cmd::BiasTee(_) | Cmd::AaSweep(_) => {}
            }
        }
        if let Some(hz) = pending_center.take() {
            if last_apply.elapsed() >= Duration::from_millis(50) {
                let (fmin, fmax) = (
                    status.freq_min.load(O::Relaxed),
                    status.freq_max.load(O::Relaxed),
                );
                if hz < fmin || hz > fmax {
                    *status.last_error.lock().unwrap() = format!(
                        "частота {:.3} МГц вне диапазона {:.0}–{:.0} МГц",
                        hz as f64 / 1e6,
                        fmin as f64 / 1e6,
                        fmax as f64 / 1e6
                    );
                    last_apply = Instant::now();
                } else {
                    let tune = if sdr_mode {
                        osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(
                            hz as f64,
                            preamp_on,
                        )))
                    } else {
                        osa.set_freq_sdr(hz)
                    };
                    match tune {
                        Ok(()) => {
                            center = hz;
                            status.center_hz.store(hz, O::Relaxed);
                            status.wanted_hz.store(hz, O::Relaxed);
                            *status.last_error.lock().unwrap() = String::new();
                            info!("приёмник #{id}: ОСА103 {center} Гц");
                        }
                        Err(e) => {
                            *status.last_error.lock().unwrap() = e.clone();
                            warn!("приёмник #{id}: перестройка ОСА103 не удалась: {e}");
                        }
                    }
                    last_apply = Instant::now();
                }
            } else {
                pending_center = Some(hz);
            }
        }

        let (n, timed_out) = match osa.read_chunk(&mut raw, 100) {
            Ok(v) => v,
            Err(e) => break Err(anyhow::anyhow!(e)),
        };
        if timed_out || n == 0 {
            // Прибор периодически замирает на несколько секунд. Вместо
            // перезапуска приёма подталкиваем его: повторяем кадр режима и
            // таблицы — после этого поток обычно возвращается сам.
            if sdr_mode && std::env::var("PRISMA_OSA_NONUDGE").is_err() && last_data.elapsed() > Duration::from_secs(2) && last_nudge.elapsed() > Duration::from_secs(2) {
                last_nudge = Instant::now();
                let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(center as f64, preamp_on)));
                for block in 0..8 {
                    let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::ramp_body(block)));
                }
                info!("приёмник #{id}: ОСА103 молчит — повторил кадр режима и таблицы");
            }
            // прибор раз в минуту замирает на пару секунд по своему усмотрению:
            // это не обрыв, перезапускать приём из-за него нельзя
            if last_data.elapsed() > Duration::from_secs(4) {
                // Лёгкое восстановление: сброс буферов USB и повторный запуск
                // без перезаливки ПЛИС. Полный перезапуск стоит 4,6 с на
                // битстрим, а поток обычно возвращается и без него.
                light_tries += 1;
                if light_tries > 1 {
                    break Err(anyhow::anyhow!("ОСА103 молчит дольше двенадцати секунд"));
                }
                warn!("приёмник #{id}: ОСА103 заглох — лёгкий перезапуск (попытка {light_tries})");
                osa.purge_rx(6);
                let _ = osa.write_raw(&[0xa5, 0x00, 0x00]);
                let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(center as f64, preamp_on)));
                for block in 0..8 {
                    let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::ramp_body(block)));
                }
                stream = osa_sdr::SampleStream::new();
                last_data = Instant::now();
                continue;
            }
            continue;
        }
        rec::write(rec::Kind::Iq, &raw[..n]);
        total_bytes += n as u64;
        // разбор потока прибора: PRISMA_OSA_RAWDUMP=файл сохраняет сырые
        // посылки USB до снятия служебных байт
        if let Ok(path) = std::env::var("PRISMA_OSA_RAWDUMP") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(&(n as u32).to_le_bytes());
                let _ = f.write_all(&raw[..n]);
            }
        }
        stream.push_packet(&raw[..n]);
        let samples = stream.drain_samples();
        if samples.is_empty() {
            // Байты идут, а кадров нет — прибор замолчал на уровне потока.
            // Повторяем кадр режима с таблицами, не дожидаясь перезапуска.
            if sdr_mode && std::env::var("PRISMA_OSA_NONUDGE").is_err() && last_data.elapsed() > Duration::from_secs(2) && last_nudge.elapsed() > Duration::from_secs(3) {
                last_nudge = Instant::now();
                let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(center as f64, preamp_on)));
                for block in 0..8 {
                    let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::ramp_body(block)));
                }
                info!("приёмник #{id}: ОСА103 не отдаёт кадров — повторил кадр режима и таблицы");
            }
            if last_data.elapsed() > Duration::from_secs(4) {
                light_tries += 1;
                if light_tries > 1 {
                    break Err(anyhow::anyhow!("ОСА103 молчит дольше двенадцати секунд"));
                }
                warn!("приёмник #{id}: ОСА103 заглох — лёгкий перезапуск (попытка {light_tries})");
                osa.purge_rx(6);
                let _ = osa.write_raw(&[0xa5, 0x00, 0x00]);
                let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::config_body(center as f64, preamp_on)));
                for block in 0..8 {
                    let _ = osa.send_body(&osa_sdr::pack(&osa_sdr_proto::ramp_body(block)));
                }
                stream = osa_sdr::SampleStream::new();
                last_data = Instant::now();
                continue;
            }
            continue;
        }
        last_data = Instant::now();
        status.alive.store(true, O::Relaxed);
        // Частота потока ОСА103 не постоянна: цифры идут целыми кадрами по
        // 1024 пары (18,4 мс), и их приход плавает от 54 000 до 56 000 в/с
        // (замер: к 8-й с ~55 400, к 28-й ~56 000, потом деградирует).
        // Поэтому ставку непрерывно замеряем по времени прихода кадров:
        // до 1,5 с — копим отсчёты и не пускаем в обработку, дальше — раз в
        // 0,5 с уточняем по двум последним окнам (сглаживает шаг кадра) и
        // отдаём в спектр, звук и декодеры вместе со ставкой.
        if !rate_measured {
            // не держим отсчёты в стороне: панорама и звук идут сразу с
            // номинальной ставкой, замер только уточняет её через пару секунд
            measure_pairs += (samples.len() / 2) as u64;
            let w = match measure_win {
                Some(t) => t,
                None => {
                    let t = Instant::now();
                    measure_win = Some(t);
                    t
                }
            };
            let elapsed = w.elapsed().as_secs_f64();
            if elapsed >= 4.0 && measure_pairs >= 100_000 {
                rate_measured = true;
                rate_last = Instant::now();
                rate_pairs_last = measure_pairs;
                // первая оценка сразу, чтоб панорама не ждала ещё секунду
                let hz = ((measure_pairs as f64 / elapsed).round() as u32).clamp(40_000, 70_000);
                cur_rate = Some(hz);
                status.rate_hz.store(hz, O::Relaxed);
                info!("приёмник #{id}: ОСА103: частота потока {hz} Гц (замер {elapsed:.2} с)");
                rate_logged = true;
            } else {
                // планка нормального потока не ниже первого кадра (иначе
                // первые полсекунды с меньшей скоростью давали накопление
                // 0,65 с < 1,0 с и «ОСА103 молчит» через три секунды)
                // планка: не меньше 40 000 пар к 1 с (нормально 50–55 тыс.)
                if measure_pairs > 40_000 && elapsed > 1.0 {
                    rate_measured = true;
                    rate_last = Instant::now();
                    rate_pairs_last = measure_pairs;
                } else {
                    if pending.len() > 55_000 * 4 * 2 {
                        pending.drain(..pending.len() - 55_000 * 2 * 2);
                    }
                    continue;
                }
            }
        }
        // Скользящая оценка ставки: окно 4 с по счёту пар в обработку (кадры
        // по 1024 пары приходят с паузами 1–3 мс; на 2 с разброс был ±3–5%,
        // на 4 с ±0,5–1%). Перестройка гетеродина без сброса буферов.
        // Ставка ОСА в SDR-режиме жёсткая: 65 104 отсчёта/с (подтверждено
        // эталонной реализацией — ExtIoSetSrate на железо не влияет). Замер по
        // байтам плавает на ±15 тыс. и каждый раз пересчитывал ось частот,
        // из-за чего панорама «тикала» в сторону. Поэтому в этом режиме шкалу
        // не трогаем: она постоянна.
        if !sdr_mode && rate_last.elapsed() >= Duration::from_secs(4) {
            let dt = rate_last.elapsed().as_secs_f64();
            let dp = measure_pairs - rate_pairs_last;
            rate_last = Instant::now();
            rate_pairs_last = measure_pairs;
            let hz = (dp as f64 / dt).round() as u32;
            // заведомо низкая (пауза/сбой шины) или высокая — отбрасываем
            if (40_000..70_000).contains(&hz) {
                // фактические замеры: через ~10 с ~55 000, через ~30 с ~55 900,
                // дальше до ~57 000: дрейф плавный, поэтому сглаживаем слабо
                // (0,5 замер + 0,5 текущее), а не зажимаем шаг
                let hz = match cur_rate {
                    Some(prev) => (prev as f64 * 0.5 + hz as f64 * 0.5).round() as u32,
                    None => hz,
                };
                if cur_rate != Some(hz) {
                    cur_rate = Some(hz);
                    // шкала идёт за фактической ставкой потока: если она
                    // разойдётся с данными, звук выходит медленнее нужного
                    // и захлёбывается, а частоты съезжают
                    status.rate_hz.store(hz, O::Relaxed);
                }
            }
        }
        if !rate_logged {
            if let Some(hz) = cur_rate {
                rate_logged = true;
                info!("приёмник #{id}: ОСА103: частота потока {hz} Гц (замер {:.2} с)", measure_win.map(|w| w.elapsed().as_secs_f64()).unwrap_or(0.0));
            }
        }
        // после замера отдаём накопленное (один раз), дальше — каждую порцию
        // как пришла; до первого замера в спектр ничего не пускаем
        let samples: Vec<i16> = if !pending.is_empty() {
            let mut b = std::mem::take(&mut pending);
            b.extend_from_slice(&samples);
            b
        } else {
            samples
        };
        // счётчик пар без повторов: всё накопленное до замера + всё, что
        // проходит в обработку
        total_pairs += (samples.len() / 2) as u64;
        measure_pairs = total_pairs;
        // Кадр прибора — 512 пар (I, Q): оба канала несут один вещественный
        // отсчёт АЦП, так что это 65 104 вещественных отсчёта/с (такая ставка
        // в настройках родной DLL: SrateInExtIO=65104). osa_sdr::real_to_iq
        // восстанавливает вещественный отсчёт из пары проекцией на главную
        // ось ковариации (I, Q) и делает из него односторонний аналитический
        // сигнал 0–30 кГц — иначе на панораме зеркало на ±f и гребёнка.
        raw_rms = {
            let n = samples.len().max(1) as f64;
            (samples.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>() / n).sqrt()
        };
        // В настоящем SDR-режиме прибор отдаёт готовые пары I/Q (корреляция
        // каналов около нуля, СКО разные) — их надо отдавать как есть, без
        // восстановления вещественного сигнала: иначе квадратура разрушается.
        // Старый путь (real_to_iq) нужен только для кадра анализатора 0x04.
        let mut chunk = if sdr_mode {
            let mut out = Vec::with_capacity(samples.len() * 2);
            for v in samples {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        } else {
            osa_sdr::real_to_iq(&samples, &mut osa_state)
        };
        // диагностика выхода: у одностороннего аналитического сигнала I и Q
        // по определению в квадратуре (корреляция по порции не показательна),
        // Постоянная составляющая АЦП даёт столб ровно в центре настройки и
        // его зеркала — на LPD-каналах, где несущих нет вовсе, это видно
        // особенно ясно. Вычитаем медленно плывущее среднее (около 1 Гц).
        if std::env::var("PRISMA_OSA_NODC").is_err() {
            const A: f32 = 0.0005;
            for c in chunk.chunks_exact_mut(4) {
                let i = i16::from_le_bytes([c[0], c[1]]) as f32;
                let q = i16::from_le_bytes([c[2], c[3]]) as f32;
                dc_i += (i - dc_i) * A;
                dc_q += (q - dc_q) * A;
                let xi = (i - dc_i).clamp(-32768.0, 32767.0) as i16;
                let xq = (q - dc_q).clamp(-32768.0, 32767.0) as i16;
                c[0..2].copy_from_slice(&xi.to_le_bytes());
                c[2..4].copy_from_slice(&xq.to_le_bytes());
            }
        }
        // Кадр «у рельса» (АЦП прибора ушёл в насыщение) — это импульс
        // постоянки: в спектре он поднимает центр на десятки дБ и сбрасывает
        // водопад. Такие порции не пускаем ни в панораму, ни в звук.
        if sdr_mode {
            let mut rail = 0usize;
            let mut total = 0usize;
            for c in chunk.chunks_exact(4) {
                total += 1;
                let i = i16::from_le_bytes([c[0], c[1]]);
                let q = i16::from_le_bytes([c[2], c[3]]);
                if i.abs() >= 31_800 || q.abs() >= 31_800 {
                    rail += 1;
                }
            }
            if total > 64 && rail * 2 > total {
                // Такую порцию просто не отдаём дальше: обнулять её нельзя —
                // панорама рисует нули тёмной полосой и кажется, что водопад
                // «обнулился»; в звук нули дают провал.
                dc_i = 0.0;
                dc_q = 0.0;
                continue;
            }
        }
        // поэтому смотрим СКО I и Q и сколько кадров отбраковано гейтом
        {
            use std::sync::atomic::AtomicU64;
            static N: AtomicU64 = AtomicU64::new(0);
            let mut si = Vec::new();
            let mut sq = Vec::new();
            for c in chunk.chunks_exact(4) {
                si.push(i16::from_le_bytes([c[0], c[1]]) as f64);
                sq.push(i16::from_le_bytes([c[2], c[3]]) as f64);
            }
            if si.len() > 64 {
                let n = si.len() as f64;
                let (mi, mq) = (si.iter().sum::<f64>() / n, sq.iter().sum::<f64>() / n);
                let (mut cii, mut cqq, mut ciq) = (0.0, 0.0, 0.0);
                for k in 0..si.len() {
                    let a = si[k] - mi;
                    let b = sq[k] - mq;
                    cii += a * a;
                    cqq += b * b;
                    ciq += a * b;
                }
                let corr = ciq / ((cii * cqq).sqrt().max(1.0));
                let k = N.fetch_add(1, O::Relaxed);
                if k % 200 == 0 {
                    info!(
                        "ОСА выход: СКО I {:.0} Q {:.0}, связь I/Q {:+.2}, АРУ {:.2}, кадров {} (укороченных {}, отбраковано {}, пустых {}, у рельса {})",
                        (cii / n).sqrt(),
                        (cqq / n).sqrt(),
                        corr,
                        osa_state.gain,
                        osa_state.frames_out,
                        stream.short_frames,
                        osa_state.frames_gated,
                        osa_state.frames_empty,
                        osa_state.frames_rail
                    );
                }
            }
        }
        // в звук и декодеры — каждую порцию сразу, без ожидания окна БПФ;
        // накопленный до замера ставки буфер уходит в звук одной порцией
        // только при первом замере; здесь уже обычная порция
        if let Ok(path) = std::env::var("PRISMA_OSA_IQDUMP") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(&chunk);
            }
        }
        if cur_rate.is_some() {
            let piece = chunk.clone();
            let _ = iq.send(Arc::new(piece));
            frames_tx += 1;
        }
        // Окно БПФ — FFT_BINS пар по 4 байта: копим, пока не наберётся; потом
        // сдвигаем окно (хвост остаётся, к нему добавляется новая порция).
        iq_accum.extend_from_slice(&chunk);
        if iq_accum.len() < FFT_BINS * 4 {
            continue;
        }
        let keep = iq_accum.len() - FFT_BINS * 4;
        if keep > 0 {
            iq_accum.drain(..keep);
        }
        if last_frame_sent.elapsed() >= Duration::from_millis(50) {
            last_frame_sent = Instant::now();
            let bins = spectrum.compute(&iq_accum);
            let frame = Arc::new(dsp::pack_frame(
                id,
                status.center_hz.load(O::Relaxed),
                status.rate_hz.load(O::Relaxed),
                bins,
            ));
            rec::write(rec::Kind::Spec, &frame);
            let _ = frames.send(frame);
        }
        if last_stat.elapsed() >= Duration::from_secs(5) {
            let dt = last_stat.elapsed().as_secs_f64();
            let dp = stream.samples - last_samples;
            let df = stream.frames_seen - last_frames;
            let dtel = stream.telemetry_seen - last_tel;
            last_stat = Instant::now();
            last_samples = stream.samples;
            last_frames = stream.frames_seen;
            last_tel = stream.telemetry_seen;
            info!(
                "приёмник #{id} ОСА103 SDR: {:.0} кБ/с, уровень {:.0}, порций {frames_tx}, пар I/Q {:.0} квыб/с, кадров {}, телеметрии {}",
                total_bytes as f64 / dt / 1024.0,
                raw_rms,
                dp as f64 / 2.0 / dt / 1000.0,
                df,
                dtel
            );
            total_bytes = 0;
            frames_tx = 0;
        }
    };
    let _ = RecvTimeoutError::Timeout;
    status.alive.store(false, O::Relaxed);
    outcome
}

fn spawn_source(
    backend: &str,
    driver: &str,
    index: u32,
    center: u32,
    rate: u32,
    gain_db: f64,
    ppm: i32,
    bias_tee: bool,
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

    let mut cmd = rtl_sdr_command();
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
    if bias_tee {
        // питание антенны по кабелю: 5 В на разъёме
        cmd.arg("-T");
    }
    // Ниже 24 МГц тюнер не тянет: включаем прямую оцифровку, как в документации
    if center < 24_000_000 {
        cmd.arg("-D");
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("rtl_sdr не запустился: {e}"))?;
    let mut out = child.stdout.take().ok_or("у rtl_sdr нет выхода")?;
    // stderr rtl_sdr: перехватываем и следим за признаками того, что тюнер не
    // встал на частоту (i2c-ошибки). Без этого поток шума исправно идёт
    // часами, а приёмник стоит не там.
    let tuner_failed = Arc::new(AtomicBool::new(false));
    if let Some(mut err) = child.stderr.take() {
        let flag = tuner_failed.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 1024];
            let mut line = String::new();
            loop {
                match err.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        line.push_str(&String::from_utf8_lossy(&buf[..n]));
                        while let Some(pos) = line.find('\n') {
                            let l: String = line.drain(..=pos).collect();
                            let l = l.trim();
                            if !l.is_empty() {
                                tracing::debug!("rtl_sdr: {l}");
                            }
                            if l.contains("Failed to set center freq")
                                || l.contains("r82xx_init: failed")
                                || l.contains("r82xx_set_freq: failed")
                            {
                                flag.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        });
    }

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
            if tuner_failed.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "тюнер не встал на {:.3} МГц: rtl_sdr не смог настроить тюнер",
                    center as f64 / 1e6
                ));
            }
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
            if let Ok((c2, r2)) = spawn_source(&backend_copy, &driver_copy, index, center, rate, gain_db, ppm, bias_tee) {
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

/// Запоминаем, где слушатель оставил приёмник: переживает перезапуск сервера.
fn save_tuned(hz: &u32, id: u8) {
    let path = config::AppConfig::tuned_path();
    let mut list: Vec<u32> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if list.len() <= id as usize {
        list.resize(id as usize + 1, 0);
    }
    list[id as usize] = *hz;
    if let Ok(text) = serde_json::to_string(&list) {
        let _ = std::fs::write(&path, text);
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
    tuned_hz: Arc<AtomicU32>,
    journal: Arc<journal::Journal>,
) {
    let mut step = 0usize;
    let mut last_hw_try = std::time::Instant::now() - std::time::Duration::from_secs(120);
    // последняя частота, которую выбрал слушатель: после перезапуска
    // сервера и сбоя потока мы возвращаемся сюда, а не на умолчание
    let last_tuned = tuned_hz.load(Ordering::Relaxed);
    if last_tuned > 0 {
        status.wanted_hz.store(last_tuned, Ordering::Relaxed);
    }

    let is_rtl = cfg.backend != "osa" && cfg.backend != "soapy";

    loop {
        // Прибор пробуем раз в минуту, а не на каждом круге: иначе демо
        // и железо дёргают друг друга.
        // Сброс USB-порта делаем только вручную: скрипт deploy/prisma-usb-reset.
        // Автоматически его дёргать нельзя, сброс рвёт уже рабочее подключение
        // и прибор после него не отдаёт данные.
        let demo = demo || DEMO_ON.load(Ordering::Relaxed);

        // Слот из настроек живёт всегда: если прибора физически нет на шине
        // (выдернули), не долбим его открытием раз в минуту, а честно ждём
        // появления и поднимаемся, когда он пришёл.
        let present = if cfg.backend == "osa" {
            osa103::present()
        } else if cfg.backend == "soapy" {
            true
        } else {
            !rtl::devices().is_empty()
        };
        if !demo && !present {
            if status.alive.swap(false, Ordering::Relaxed) {
                info!("приёмник #{id}: прибор пропал с шины, жду появления");
            }
            *status.device.lock().unwrap() = "отключён, ждём".to_string();
            *status.last_error.lock().unwrap() = String::new();
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        if !demo && present && info.is_none() {
            // прибор вернулся — сбрасываем счётчик попыток, пробуем сразу
            step = 0;
            last_hw_try = std::time::Instant::now() - std::time::Duration::from_secs(120);
        }

        let retry_hw = step < 3 || last_hw_try.elapsed().as_secs() >= 20;
        let hard_ok = !demo && info.is_some() && retry_hw;

        let result = match info.clone() {
            // ОСА103: свой протокол через libusb, без rtl_sdr/rx_sdr
            Some(dev) if cfg.backend == "osa" && (demo || !DEMO_ON.load(Ordering::Relaxed)) => {
                last_hw_try = std::time::Instant::now();
                run_osa(id, dev, cfg.clone(), status.clone(), frames.clone(), iq.clone(), &mut cmd_rx)
            }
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
                    journal.clone(),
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
        let mut backoff = 3u64;
        if let Err(e) = result {
            warn!("приёмник #{id}: {e}");
            // Тюнер не ответил по i2c: каждое новый запуск rtl_sdr снова
            // дёргает r82xx_init по шине. Частые попытки (раз в 3 с) только
            // загоняют чип глубже — ждём дольше, чтобы шина пришла в себя.
            if format!("{e}").contains("тюнер не встал") {
                backoff = 20;
            }
            step += 1;
            // прибор снова на шине — обновляем подпись (имя/серийник могли
            // смениться после переподключения)
            if step >= 3 && step % 10 == 3 && is_rtl {
                if let Some(fresh) = rtl::devices().into_iter().find(|d| d.index == info.as_ref().map(|i| i.index).unwrap_or(0)) {
                    *status.device.lock().unwrap() = format!("{} {}", fresh.name, fresh.serial).trim().to_string();
                }
            }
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

        if is_rtl && !demo {
            let gone = rtl::devices().is_empty();
            if gone {
                *status.device.lock().unwrap() = "отключён, ждём".to_string();
            }
        }
        if is_rtl && !demo {
            // свисток вернулся после выдёргивания: сразу пробуем, не ждём
            // минутного отката
            let now_present = !rtl::devices().is_empty();
            if now_present && last_hw_try.elapsed().as_secs() >= 20 {
                step = 0;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(backoff));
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
    journal: Arc<journal::Journal>,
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
    let mut bias = cfg.bias_tee;
    // после сбоя потока остаёмся на той ставке, что выбрал слушатель зумом,
    // а не на лестничной: иначе зум слетает на каждой перестройке
    let picked = status.rate_hz.load(Ordering::Relaxed);
    let rate = if RATE_STEPS.contains(&picked) && picked != 0 {
        picked
    } else {
        rate.max(cfg.rate_hz)
    };

    let (mut child, mut rx): (Option<std::process::Child>, std::sync::mpsc::Receiver<Vec<u8>>) = {
        let (c, r) = spawn_source(
            &cfg.backend,
            &cfg.driver,
            info.index,
            center,
            rate.max(cfg.rate_hz),
            gain,
            cfg.ppm,
            cfg.bias_tee,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        register_source(c.id());
        (Some(c), r)
    };

    status.freq_min.store(500_000, Ordering::Relaxed);
    status.freq_max.store(1_766_000_000, Ordering::Relaxed);
    status.center_hz.store(center, Ordering::Relaxed);
    status.wanted_hz.store(center, Ordering::Relaxed);
    status.rate_hz.store(rate.max(cfg.rate_hz), Ordering::Relaxed);
    status.iq16.store(false, Ordering::Relaxed);
    status.alive.store(true, Ordering::Relaxed);
    *status.device.lock().unwrap() = format!("{} {}", info.name, info.serial).trim().to_string();
    info!(
        "приёмник #{id}: центр {center} Гц, дискретизация {} Гц, источник rtl_sdr",
        rate.max(cfg.rate_hz)
    );

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
    let mut last_frame_sent =
        std::time::Instant::now() - std::time::Duration::from_millis(100);
    // если поток молчит дольше трёх секунд, приёмник считаем отвалившимся:
    // свисток после переподключения может открыться, но не отдавать данные
    let mut last_data = std::time::Instant::now();
    let mut last_stat = std::time::Instant::now();

    let mut last_apply = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut pending_center: Option<u32> = None;
    let mut pending_preamp: Option<bool> = None;
    let mut pending_gain: Option<f64> = None;
    let mut pending_rate: Option<u32> = None;
    let mut pending_bias: Option<bool> = None;

    let outcome = loop {
        // Не чаще четырёх раз в секунду: ползунок шлёт событие на каждое движение.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::Center(hz) => pending_center = Some(hz),
                Cmd::Gain(db) => pending_gain = Some(db),
                Cmd::Rate(hz) => pending_rate = Some(hz),
                Cmd::BiasTee(b) => pending_bias = Some(b),
                Cmd::AaSweep(_) | Cmd::Preamp(_) => {}
            }
        }
        if last_apply.elapsed() >= std::time::Duration::from_millis(250) {
            let mut restart = false;
            if let Some(db) = pending_gain.take() {
                gain = db;
                restart = true;
            }
            if let Some(b) = pending_bias.take() {
                bias = b;
                restart = true;
            }
            if let Some(hz) = pending_rate.take() {
                // у ОСА103 ставка своя и не перестраивается: зум ей не страшен
                if cfg.backend != "osa" {
                    status.rate_hz.store(hz, Ordering::Relaxed);
                    restart = true;
                }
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
                    // частота просимая: переживает сбой потока, пока не
                    // сменится настройками или новой перестройкой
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
                match spawn_source(&cfg.backend, &cfg.driver, info.index, center, cur_rate, gain, cfg.ppm, bias) {
                    Ok((c, r)) => {
                        register_source(c.id());
                        child = Some(c);
                        rx = r;
                        status.center_hz.store(center, Ordering::Relaxed);
                        status.wanted_hz.store(center, Ordering::Relaxed);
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
        // мягко, как и при перестройке: SIGKILL оставляет интерфейс USB
        // занятым, и следующий запуск не может его забрать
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
    status.iq16.store(false, Ordering::Relaxed);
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
            match cmd {
                Cmd::Center(hz) => {
                    status.center_hz.store(hz, Ordering::Relaxed);
                    status.wanted_hz.store(hz, Ordering::Relaxed);
                }
                Cmd::Rate(hz) => {
                    status.rate_hz.store(hz.clamp(250_000, 3_200_000), Ordering::Relaxed);
                }
                Cmd::Gain(_) | Cmd::BiasTee(_) | Cmd::AaSweep(_) | Cmd::Preamp(_) => {}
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
