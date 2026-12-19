//! Журнал приёма: всё, что поймали декодеры и ADS-B, ложится в файлы по
//! месяцам `logs/ГГГГ-ММ.jsonl`. Одна строка — одно событие в JSON.
//!
//! Запись синхронная (файл маленький, строки редкие), чтение постраничное
//! по найденным месяцам — так страница истории не перебирает весь архив.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Одно событие приёма.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Event {
    /// время по UTC, секунды от эпохи
    pub ts: i64,
    /// тип: aircraft, aprs, pocsag, ft8
    pub kind: String,
    /// чей это приёмник
    pub rx: u8,
    /// частота, на которой поймано
    pub freq_hz: u32,
    /// имя или позывной/ICAO
    pub id: String,
    /// текст (декод, инфо)
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_ft: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_kt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<f64>,
}

pub struct Journal {
    dir: PathBuf,
    /// не писать одно и то же чаще раза в минуту
    last: Mutex<Vec<(String, i64)>>,
}

impl Journal {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            last: Mutex::new(Vec::new()),
        }
    }

    pub fn month_now(ts: i64) -> String {
        Self::month_of(ts)
    }

    fn month_of(ts: i64) -> String {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let t = ts;
        unsafe { libc::gmtime_r(&t, &mut tm) };
        format!("{:04}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1)
    }

    pub fn path_for(&self, ts: i64) -> PathBuf {
        self.dir.join(format!("{}.jsonl", Self::month_of(ts)))
    }

    /// Служебный шум декодеров — не событие эфира: строки вроде
    /// «EOF on input file ...» от jt9 в журнал не пишем.
    fn is_service_line(ev: &Event) -> bool {
        let t = ev.text.trim();
        ev.kind == "ft8" && (t.starts_with("EOF on input file") || t.starts_with("<DecodeFinished"))
    }

    /// Пишем событие, если такое же не писалось последнюю минуту.
    pub fn append(&self, ev: Event) -> bool {
        if Self::is_service_line(&ev) {
            return false;
        }
        let key = format!("{}|{}|{}", ev.kind, ev.id, ev.text);
        {
            let mut last = self.last.lock().unwrap();
            let now = ev.ts;
            if last.iter().any(|(k, t)| *k == key && now - *t < 60) {
                return false;
            }
            last.retain(|(_, t)| now - *t < 3600);
            last.push((key, now));
        }
        let path = self.path_for(ev.ts);
        let line = match serde_json::to_string(&ev) {
            Ok(l) => l,
            Err(_) => return false,
        };
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(f, "{line}");
            return true;
        }
        false
    }

    /// Месяцы, по которым есть журнал: от нового к старому, плюс число строк.
    pub fn months(&self) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            let mut names: Vec<String> = rd
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".jsonl"))
                .collect();
            names.sort();
            names.reverse();
            for n in names {
                let month = n.trim_end_matches(".jsonl").to_string();
                let count = std::fs::read_to_string(self.dir.join(&n))
                    .map(|t| t.lines().count())
                    .unwrap_or(0);
                out.push(serde_json::json!({ "month": month, "count": count }));
            }
        }
        out
    }

    /// События за месяц: фильтр по типу и подстроке. Отдаём новые первыми,
    /// не больше `limit`.
    pub fn events(&self, month: &str, kind: Option<&str>, query: Option<&str>, limit: usize) -> Vec<Event> {
        // месяц из строки — только цифры и дефис, чтобы не выйти из каталога
        if !month.chars().all(|c| c.is_ascii_digit() || c == '-') || month.is_empty() {
            return Vec::new();
        }
        let path: &Path = &self.dir.join(format!("{month}.jsonl"));
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let q = query.map(|s| s.to_lowercase());
        let mut out: Vec<Event> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .filter(|e| !Self::is_service_line(e))
            .filter(|e| kind.is_none_or(|k| k == "all" || e.kind == k))
            .filter(|e| match &q {
                Some(s) if !s.is_empty() => {
                    e.id.to_lowercase().contains(s) || e.text.to_lowercase().contains(s)
                }
                _ => true,
            })
            .collect();
        out.sort_by(|a, b| b.ts.cmp(&a.ts));
        out.truncate(limit);
        out
    }
}
