//! Призма SDR — сервер приёма. Этап 0: один свисток, водопад, настройка.

mod audio;
mod dsp;
mod rtl;

use std::sync::atomic::{AtomicU32, Ordering};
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
const READ_BYTES: usize = FFT_BINS * 2 * 4; // четыре набора IQ на кадр

/// Ступени частоты дискретизации от быстрой к осторожной. Экземпляры свистков
/// держат верхнюю по-разному: если поток рвётся, пробуем следующую.
const RATE_LADDER: [u32; 3] = [2_400_000, 1_920_000, 1_536_000];

#[derive(Clone)]
struct App {
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    cmd: mpsc::UnboundedSender<Cmd>,
    status: Arc<Status>,
}

#[derive(Default)]
struct Status {
    center_hz: AtomicU32,
    rate_hz: AtomicU32,
    freq_min: AtomicU32,
    freq_max: AtomicU32,
    device: Mutex<String>,
}

impl Status {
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

enum Cmd {
    Center(u32),
    Gain(f64),
}

#[derive(Serialize)]
struct StatusOut {
    device: String,
    center_hz: u32,
    rate_hz: u32,
    freq_min: u32,
    freq_max: u32,
    bins: usize,
}

#[derive(Deserialize)]
struct TuneIn {
    center_hz: Option<u32>,
    gain_db: Option<f64>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let devices = rtl::devices();
    let demo = std::env::var("PRISMA_DEMO").is_ok();
    if devices.is_empty() {
        warn!("свистков не найдено — запускаю демо-источник, чтобы проверить цепочку");
    }
    for d in &devices {
        info!("найден приёмник #{}: {} {}", d.index, d.name, d.serial);
    }

    let status = Arc::new(Status::default());
    let (frames, _) = broadcast::channel::<Arc<Vec<u8>>>(16);
    let (iq, _) = broadcast::channel::<Arc<Vec<u8>>>(64);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();

    let app_state = App {
        frames: frames.clone(),
        iq: iq.clone(),
        cmd: cmd_tx,
        status: status.clone(),
    };

    // Приёмник живёт в своём потоке: чтение синхронное, так проще и предсказуемее.
    // Свисток может отвалиться от шины — поток это переживает и подхватывает его снова.
    {
        let status = status.clone();
        let frames = frames.clone();
        let iq = iq.clone();
        std::thread::spawn(move || {
            let mut cmd_rx = cmd_rx;
            let mut step = 0usize;
            loop {
                let devices = rtl::devices();
                let rate = RATE_LADDER[step % RATE_LADDER.len()];
                let result = match devices.first().cloned() {
                    Some(info) if !demo => run_receiver(
                        info,
                        status.clone(),
                        frames.clone(),
                        iq.clone(),
                        &mut cmd_rx,
                        rate,
                    ),
                    _ => run_demo(status.clone(), frames.clone(), iq.clone(), &mut cmd_rx),
                };
                match result {
                    Ok(()) => {}
                    Err(e) => {
                        warn!("приём остановлен: {e}");
                        step += 1;
                        warn!("следующая ступень: {} Гц", RATE_LADDER[step % RATE_LADDER.len()]);
                    }
                }
                if rtl::devices().is_empty() {
                    *status.device.lock().unwrap() = "приёмник отключён, ждём".to_string();
                    warn!("свистка на шине нет, проверяю снова");
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        });
    }

    let app = Router::new()
        .route("/api/status", get(api_status))
        .route("/api/tune", post(api_tune))
        .route("/ws", get(ws_handler))
        .fallback_service(ServeDir::new("web"))
        .with_state(app_state);

    let addr = std::env::var("PRISMA_ADDR").unwrap_or_else(|_| "0.0.0.0:8073".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("Призма SDR слушает http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn api_status(State(app): State<App>) -> impl IntoResponse {
    Json(StatusOut {
        device: app.status.device.lock().unwrap().clone(),
        center_hz: app.status.center_hz.load(Ordering::Relaxed),
        rate_hz: app.status.rate_hz.load(Ordering::Relaxed),
        freq_min: app.status.freq_min.load(Ordering::Relaxed),
        freq_max: app.status.freq_max.load(Ordering::Relaxed),
        bins: FFT_BINS,
    })
}

async fn api_tune(State(app): State<App>, Json(req): Json<TuneIn>) -> impl IntoResponse {
    if let Some(hz) = req.center_hz {
        if let Err(reason) = app.status.check_freq(hz) {
            return Json(serde_json::json!({ "ok": false, "reason": reason }));
        }
        let _ = app.cmd.send(Cmd::Center(hz));
    }
    if let Some(g) = req.gain_db {
        let _ = app.cmd.send(Cmd::Gain(g));
    }
    Json(serde_json::json!({ "ok": true }))
}

async fn ws_handler(ws: WebSocketUpgrade, State(app): State<App>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| ws_loop(socket, app))
}

async fn ws_loop(mut socket: WebSocket, app: App) {
    let mut rx = app.frames.subscribe();
    let mut iq_rx = app.iq.subscribe();

    let mut audio_on = false;
    let mut chan: Option<audio::Channel> = None;
    let mut offset_hz = 0.0f32;
    let mut mode = audio::Mode::Usb;
    let mut waiting: Vec<f32> = Vec::new();
    let mut rate = app.status.rate_hz.load(Ordering::Relaxed);

    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Ok(bytes) => {
                    if socket.send(Message::Binary(bytes.as_ref().clone().into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },

            chunk = iq_rx.recv(), if audio_on => match chunk {
                Ok(bytes) => {
                    let r = app.status.rate_hz.load(Ordering::Relaxed);
                    if r != rate { rate = r; chan = None; }
                    if chan.is_none() {
                        waiting.clear();
                        chan = Some(audio::Channel::new(mode, offset_hz, rate as f32));
                    }
                    let Some(ch) = chan.as_mut() else { continue };
                    ch.process(&bytes, &mut waiting);
                    while waiting.len() >= 960 {
                        let samples: Vec<f32> = waiting.drain(..960).collect();
                        let center = app.status.center_hz.load(Ordering::Relaxed);
                        let frame = audio::pack_audio(center, &samples);
                        if socket.send(Message::Binary(frame.into())).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => continue,
            },

            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                    match v.get("cmd").and_then(|c| c.as_str()) {
                        Some("audio") => {
                            audio_on = v.get("on").and_then(|b| b.as_bool()).unwrap_or(true);
                            if let Some(m) = v.get("mode").and_then(|m| m.as_str()) {
                                mode = audio::Mode::from_str(m);
                                chan = None;
                            }
                            if let Some(o) = v.get("offset_hz").and_then(|o| o.as_f64()) {
                                offset_hz = o as f32;
                                match chan.as_mut() {
                                    Some(ch) => ch.set_offset(offset_hz, rate as f32),
                                    None => {}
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
                                match app.status.check_freq(hz) {
                                    Ok(()) => { let _ = app.cmd.send(Cmd::Center(hz)); }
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

fn run_demo(
    status: Arc<Status>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
) -> anyhow::Result<()> {
    let rate: u32 = 2_400_000;
    status.rate_hz.store(rate, Ordering::Relaxed);
    status.center_hz.store(14_074_000, Ordering::Relaxed);
    *status.device.lock().unwrap() = "демо (без свистка)".to_string();
    info!("демо-источник: дискретизация {rate} Гц");

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
    let mut buf = vec![0u8; READ_BYTES];
    let mut phase = 0.0f32;
    let mut t: u64 = 0;
    let mut rounds: u64 = 0;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let Cmd::Center(hz) = cmd {
                let got = status.center_hz.swap(hz, Ordering::Relaxed);
                let _ = got;
            }
        }

        // два тона в полосе плюс шум
        let step = std::f32::consts::TAU / 64.0;
        for i in 0..READ_BYTES / 2 {
            phase += step;
            let n = (t as f32 * 0.0000001).sin() * 0.25;
            let a = 0.30 * (phase * 0.37 + n).sin();
            let b = 0.18 * (phase * 1.31 + n * 2.0).sin();
            let noise = ((t.wrapping_mul(1103515245).wrapping_add(12345) >> 16) & 0xff) as f32 / 255.0 - 0.5;
            let v = (a + b + noise * 0.25).clamp(-1.0, 1.0) * 127.0 + 127.5;
            let q = ((phase * 0.11).cos() * 0.2 + noise * 0.2).clamp(-1.0, 1.0) * 127.0 + 127.5;
            buf[i * 2] = v as u8;
            buf[i * 2 + 1] = q as u8;
            t = t.wrapping_add(1);
        }

        let bins = spectrum.compute(&buf);
        let frame = Arc::new(dsp::pack_frame(
            status.center_hz.load(Ordering::Relaxed),
            bins,
        ));
        let _ = frames.send(frame);
        let _ = iq.send(Arc::new(buf.clone()));
        std::thread::sleep(std::time::Duration::from_millis(60));

        // как только свисток воткнули, уступаем ему место
        rounds += 1;
        if rounds % 16 == 0 && !rtl::devices().is_empty() {
            info!("появился свисток, переключаюсь на него");
            return Ok(());
        }
    }
}

fn run_receiver(
    info: rtl::DeviceInfo,
    status: Arc<Status>,
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    iq: broadcast::Sender<Arc<Vec<u8>>>,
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

    let dev = std::sync::Arc::new(rtl::Device::open(info.index).map_err(|e| anyhow::anyhow!(e))?);

    let center = 14_074_000;
    let (got_center, got_rate) = dev
        .configure(center, rate, 0)
        .map_err(|e| anyhow::anyhow!(e))?;
    dev.set_gain(-1.0);

    let (fmin, fmax) = dev.freq_range();
    status.freq_min.store(fmin, Ordering::Relaxed);
    status.freq_max.store(fmax, Ordering::Relaxed);
    status.center_hz.store(got_center, Ordering::Relaxed);
    status.rate_hz.store(got_rate, Ordering::Relaxed);
    *status.device.lock().unwrap() = format!("{} {}", info.name, info.serial).trim().to_string();
    info!("приём: центр {got_center} Гц, дискретизация {got_rate} Гц");

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    {
        let dev = dev.clone();
        std::thread::spawn(move || {
            let ctx = Box::into_raw(Box::new(Ctx { tx }));
            let result = dev.stream(ctx as *mut std::ffi::c_void, on_data);
            // освобождаем контекст только после остановки потока
            unsafe { drop(Box::from_raw(ctx)) };
            if let Err(e) = result {
                warn!("поток прерван: {e}");
            }
        });
    }

    let mut spectrum = dsp::Spectrum::new(FFT_BINS);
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
                        info!("перестройка на {got} Гц");
                    }
                    Err(reason) => warn!("перестройка отклонена: {reason}"),
                }
                last_apply = std::time::Instant::now();
            }
        }

        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(chunk) => {
                if chunk.len() < FFT_BINS * 2 {
                    continue;
                }
                let bins = spectrum.compute(&chunk);
                let frame = Arc::new(dsp::pack_frame(
                    status.center_hz.load(Ordering::Relaxed),
                    bins,
                ));
                let _ = frames.send(frame);
                let _ = iq.send(Arc::new(chunk));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow::anyhow!("поток прерван")),
        }
    };

    dev.stop();
    outcome
}
