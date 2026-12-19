//! Настройки сервера: читаются из файла, меняются из админки.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const CONFIG_FILE: &str = "prismasdr.json";

/// Кому доступен сервер.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// только с этой машины
    Local,
    /// вся домашняя сеть
    Lan,
    /// из интернета
    Public,
}

impl Default for Access {
    fn default() -> Self {
        Access::Lan
    }
}

/// Настройки одного приёмника.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RxConfig {
    pub name: String,
    #[serde(default)]
    pub center_hz: u32,
    #[serde(default = "default_rate")]
    pub rate_hz: u32,
    /// усиление в дБ, минус — автоматическое
    #[serde(default = "default_gain")]
    pub gain_db: f64,
    #[serde(default)]
    pub ppm: i32,
    /// питание антенны по кабелю
    #[serde(default)]
    pub bias_tee: bool,
    /// номер приёмника, каким его видит драйвер
    #[serde(default)]
    pub device_index: u32,
    /// чем принимать: rtl — свисток через rtl_sdr, soapy — любой SDR через rx_sdr
    #[serde(default = "default_backend")]
    pub backend: String,
    /// строка драйвера для SoapySDR, например driver=airspy или driver=sdrplay
    #[serde(default)]
    pub driver: String,
}

fn default_backend() -> String {
    "rtl".into()
}

fn default_rate() -> u32 {
    2_400_000
}
fn default_gain() -> f64 {
    -1.0
}

impl Default for RxConfig {
    fn default() -> Self {
        Self {
            name: "приёмник".to_string(),
            center_hz: 14_074_000,
            rate_hz: default_rate(),
            gain_db: default_gain(),
            ppm: 0,
            bias_tee: false,
            device_index: 0,
            backend: default_backend(),
            driver: String::new(),
        }
    }
}

/// Декодер на приёмнике.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecoderEntry {
    /// aprs, pocsag или ft8
    pub kind: String,
    pub freq_hz: u32,
    #[serde(default)]
    pub enabled: bool,
    /// для внешних декодеров: путь к программе и аргументы ({} — имя файла)
    #[serde(default)]
    pub program: String,
    #[serde(default)]
    pub args: String,
    /// скорость для пейджинга: 512, 1200 или 2400
    #[serde(default = "default_baud")]
    pub baud: u32,
}

fn default_baud() -> u32 {
    1200
}

impl DecoderEntry {
    pub fn aprs() -> Self {
        Self {
            kind: "aprs".into(),
            freq_hz: 144_800_000,
            enabled: false,
            program: String::new(),
            args: String::new(),
            baud: 1200,
        }
    }
    pub fn pocsag() -> Self {
        Self {
            kind: "pocsag".into(),
            freq_hz: 466_075_000,
            enabled: false,
            program: String::new(),
            args: String::new(),
            baud: 1200,
        }
    }
    pub fn ft8() -> Self {
        Self {
            kind: "ft8".into(),
            freq_hz: 14_074_000,
            enabled: false,
            program: String::new(),
            args: "-8 {}".into(),
            baud: 1200,
        }
    }
}

/// Готовая настройка: кнопка в нижней ленте.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    /// частота в герцах
    pub hz: u32,
    /// режим: USB, LSB, AM, NFM, WFM, CW
    #[serde(default = "default_preset_mode")]
    pub mode: String,
    #[serde(default = "default_low")]
    pub low_hz: f32,
    #[serde(default = "default_high")]
    pub high_hz: f32,
}

fn default_preset_mode() -> String {
    "USB".into()
}
fn default_low() -> f32 {
    200.0
}
fn default_high() -> f32 {
    2800.0
}

fn preset(name: &str, mhz: f64, mode: &str, low: f32, high: f32) -> Preset {
    Preset {
        name: name.into(),
        hz: (mhz * 1e6) as u32,
        mode: mode.into(),
        low_hz: low,
        high_hz: high,
    }
}

/// Что стоит в ленте по умолчанию: любительские диапазоны, авиация, море,
/// железная дорога, CB и прочее, что реально слышно в России.
fn default_presets() -> Vec<Preset> {
    vec![
        preset("160 м", 1.840, "LSB", -2800.0, -200.0),
        preset("80 м", 3.650, "LSB", -2800.0, -200.0),
        preset("40 м FT8", 7.074, "USB", 200.0, 2800.0),
        preset("30 м FT8", 10.136, "USB", 200.0, 2800.0),
        preset("20 м FT8", 14.074, "USB", 200.0, 2800.0),
        preset("17 м", 18.100, "USB", 200.0, 2800.0),
        preset("15 м", 21.074, "USB", 200.0, 2800.0),
        preset("12 м", 24.915, "USB", 200.0, 2800.0),
        preset("10 м", 28.074, "USB", 200.0, 2800.0),
        preset("6 м", 50.150, "USB", 200.0, 2800.0),
        preset("2 м", 145.500, "NFM", -6000.0, 6000.0),
        preset("70 см", 433.500, "NFM", -6000.0, 6000.0),
        preset("APRS", 144.800, "NFM", -6000.0, 6000.0),
        preset("авиа 121.5", 121.500, "AM", -8000.0, 8000.0),
        preset("авиа круг", 124.000, "AM", -8000.0, 8000.0),
        preset("море 16", 156.800, "NFM", -8000.0, 8000.0),
        preset("ЖД", 151.725, "NFM", -6000.0, 6000.0),
        preset("CB 15", 27.135, "AM", -6000.0, 6000.0),
        preset("пейджинг", 466.075, "NFM", -6000.0, 6000.0),
        preset("вещание", 100.000, "WFM", -100000.0, 100000.0),
        preset("UVB-76", 4.625, "USB", -2800.0, -200.0),
        preset("время RWM", 4.996, "AM", -5000.0, 5000.0),
        preset("ISM 433", 433.920, "NFM", -6000.0, 6000.0),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub access: Access,
    /// тема оформления: night, coal, day, copper, contrast, prism
    #[serde(default = "default_theme")]
    pub theme: String,
    /// язык интерфейса: ru или en
    #[serde(default = "default_lang")]
    pub language: String,
    /// позиция приёмника для карты
    #[serde(default)]
    pub lat: Option<f64>,
    #[serde(default)]
    pub lon: Option<f64>,
    /// каким приёмникам разрешено управление окном слушателями
    #[serde(default)]
    pub listeners_can_tune: bool,
    #[serde(default)]
    pub receivers: Vec<RxConfig>,
    #[serde(default = "default_decoders")]
    pub decoders: Vec<DecoderEntry>,
    #[serde(default = "default_presets")]
    pub presets: Vec<Preset>,
    /// показывать синтетический спектр, когда прибора нет или он не отвечает
    #[serde(default)]
    pub demo: bool,
}

fn default_decoders() -> Vec<DecoderEntry> {
    vec![DecoderEntry::aprs(), DecoderEntry::pocsag(), DecoderEntry::ft8()]
}

fn default_theme() -> String {
    "night".to_string()
}
fn default_lang() -> String {
    "ru".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            access: Access::default(),
            theme: default_theme(),
            language: default_lang(),
            lat: None,
            lon: None,
            listeners_can_tune: false,
            receivers: vec![RxConfig::default()],
            decoders: default_decoders(),
            presets: default_presets(),
            demo: false,
        }
    }
}

impl AppConfig {
    pub fn path() -> PathBuf {
        std::env::var("PRISMA_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(CONFIG_FILE))
    }

    /// Где лежит память о последней частоте слушателя.
    pub fn tuned_path() -> PathBuf {
        Self::path().with_extension("tuned")
    }

    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("настройки не разобраны ({}): беру умолчания", e);
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::path();
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // пишем через временный файл: оборванная запись не оставит half-файл
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(())
    }

}

/// Проверка присланных настроек: то, что нельзя, отсекаем до записи.
pub fn validate(cfg: &AppConfig) -> Result<(), String> {
    if cfg.receivers.is_empty() {
        return Err("должен остаться хотя бы один приёмник".to_string());
    }
    for rx in &cfg.receivers {
        if rx.name.trim().is_empty() {
            return Err("у приёмника должно быть имя".to_string());
        }
        // у источника osa (ОСА103) своя фиксированная ставка потока (~55,2 квыб/с): поле не проверяем
        if rx.backend != "osa" && (rx.rate_hz < 200_000 || rx.rate_hz > 3_200_000) {
            return Err(format!(
                "частота дискретизации {} вне допустимого 0,2…3,2 Мвыб/с",
                rx.rate_hz
            ));
        }
        if rx.ppm.abs() > 1000 {
            return Err("поправка частоты больше 1000 ppm — похоже на опечатку".to_string());
        }
    }
    Ok(())
}

