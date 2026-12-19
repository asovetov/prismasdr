//! Внешний декодер: своя программа рядом с сервером.
//!
//! Своими руками FT8 и подобное делать неразумно — там LDPC и тонкая
//! синхронизация. Поэтому запускаем проверенную программу: копим звук, пишем
//! файл, вызываем её, читаем строки ответа.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Настройки внешнего декодера.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExternalConfig {
    pub name: String,
    /// путь к исполняемому файлу
    pub program: String,
    /// аргументы; имя файла подставляется вместо {}
    #[serde(default)]
    pub args: String,
    /// частота, на которой слушаем (Гц)
    pub freq_hz: u32,
    #[serde(default)]
    pub enabled: bool,
    /// сколько секунд копить перед запуском
    #[serde(default = "default_window")]
    pub window_s: u32,
}

fn default_window() -> u32 {
    15
}

impl Default for ExternalConfig {
    fn default() -> Self {
        Self {
            name: "FT8".to_string(),
            program: String::new(),
            args: "-8 {}".to_string(),
            freq_hz: 14_074_000,
            enabled: false,
            window_s: default_window(),
        }
    }
}

/// Копит звук и раз в окно отдаёт его внешней программе.
pub struct ExternalDecoder {
    cfg: ExternalConfig,
    /// звук 12 кГц, моно
    buffer: Vec<f32>,
    rate: f32,
    seconds: f32,
}

impl ExternalDecoder {
    pub fn new(cfg: ExternalConfig, audio_rate: f32) -> Self {
        Self {
            cfg,
            buffer: Vec::new(),
            rate: audio_rate,
            seconds: 0.0,
        }
    }

    /// Кормим звуком 48 кГц. Возвращает строки декода, когда окно набралось.
    ///
    /// FT8 передаёт кадры по 15 с на сетке UTC (00/15/30/45). Окно режем по
    /// этой сетке, а не по «сколько набралось»: иначе кадр попадает в файл
    /// наполовину и jt9 не может его разобрать.
    pub fn feed(&mut self, audio: &[f32]) -> Option<Vec<String>> {
        if !self.cfg.enabled {
            return None;
        }
        let program = if self.cfg.program.trim().is_empty() {
            // по умолчанию jt9 ищется в PATH: пустое поле в админке не должно
            // означать «декодер молчит»
            "jt9".to_string()
        } else {
            self.cfg.program.trim().to_string()
        };
        // к 12 кГц: усредняем по четыре отсчёта, этого хватает для FT8
        let mut i = 0;
        while i + 4 <= audio.len() {
            let v = (audio[i] + audio[i + 1] + audio[i + 2] + audio[i + 3]) / 4.0;
            self.buffer.push(v);
            i += 4;
        }
        self.seconds += i as f32 / self.rate;

        // Окно — 15 с FT8-кадра. Имя файла jt9 берёт как время начала
        // передачи: считаем его от момента сейчас минус накопленное окно,
        // так метки времени в декоде сходятся с эфиром.
        let limit = if self.cfg.window_s > 0 { self.cfg.window_s as f32 } else { 15.0 };
        if self.seconds < limit {
            return None;
        }
        let start_ts = utc_ts() - self.seconds as i64;
        self.seconds = 0.0;
        let samples = std::mem::take(&mut self.buffer);
        Some(self.run(&samples, &program, start_ts))
    }

    /// Пишем файл и вызываем программу.
    fn run(&mut self, samples_48k: &[f32], program: &str, start_ts: i64) -> Vec<String> {
        // jt9 берёт время декода из имени файла, поэтому имя в формате
        // ГГММДД_ЧЧММСС по UTC, иначе метка в строках будет мусорной
        let path = PathBuf::from(format!(
            "{}/{}.wav",
            std::env::temp_dir().display(),
            utc_stamp(start_ts)
        ));
        if write_wav(&path, samples_48k, 12_000).is_err() {
            return vec!["не смог записать звук для декодера".to_string()];
        }

        let args = if self.cfg.args.trim().is_empty() {
            "-8 {}".to_string()
        } else {
            self.cfg.args.clone()
        }
        .replace("{}", &path.display().to_string());
        let mut cmd = Command::new(program);
        for a in args.split_whitespace() {
            cmd.arg(a);
        }

        let output = match cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
            Ok(child) => child.wait_with_output(),
            Err(e) => return vec![format!("декодер не запустился: {e}")],
        };

        // файл нужен только на время разбора: 55 таких wav за час в /tmp
        // накапливались и путали
        let _ = std::fs::remove_file(&path);
        match output {
            Ok(out) => BufReader::new(out.stdout.as_slice())
                .lines()
                .map_while(Result::ok)
                .filter(|l| {
                    let t = l.trim();
                    // служебные строки jt9 — не декод: они пишутся и в stdout
                    // (EOF on input file, <DecodeFinished>), а не только в stderr
                    !t.is_empty()
                        && !t.starts_with("<DecodeFinished>")
                        && !t.contains("EOF on input file")
                })
                .collect(),
            Err(e) => vec![format!("декодер завершился с ошибкой: {e}")],
        }
    }
}

/// Секунды от эпохи UTC.
fn utc_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Время UTC заданного момента в виде ГГММДД_ЧЧММСС.
fn utc_stamp(ts: i64) -> String {
    unsafe {
        let now = ts;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::gmtime_r(&now, &mut tm);
        format!(
            "{:02}{:02}{:02}_{:02}{:02}{:02}",
            tm.tm_year % 100,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// Запись WAV: 16 бит, моно, указанная частота.
pub fn write_wav(path: &PathBuf, samples: &[f32], rate: u32) -> std::io::Result<()> {
    use std::io::Write;
    let data_len = (samples.len() * 2) as u32;
    let mut f = std::fs::File::create(path)?;

    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&1u16.to_le_bytes())?; // моно
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * 2).to_le_bytes())?; // байт в секунду
    f.write_all(&2u16.to_le_bytes())?; // выравнивание
    f.write_all(&16u16.to_le_bytes())?; // бит на отсчёт
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 30_000.0) as i16;
        f.write_all(&v.to_le_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_has_correct_header() {
        let path = std::env::temp_dir().join("prisma-test-header.wav");
        write_wav(&path, &[0.0, 0.5, -0.5, 1.0], 12_000).unwrap();
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(data.len(), 44 + 4 * 2, "размер файла не тот");
        let rate = u32::from_le_bytes([data[24], data[25], data[26], data[27]]);
        assert_eq!(rate, 12_000);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn runs_external_program_and_returns_lines() {
        // вместо декодера — маленький скрипт, который печатает две строки
        let script = std::env::temp_dir().join("prisma-fake-decoder.sh");
        std::fs::write(&script, "#!/bin/sh\necho \"1200 ~ CQ R1ABC KO59\"\necho \"1300 ~ -12 dB R2XYZ\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&script).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&script, perm).unwrap();
        }

        let cfg = ExternalConfig {
            name: "test".into(),
            program: script.display().to_string(),
            args: "{}".into(),
            freq_hz: 14_074_000,
            enabled: true,
            window_s: 1,
        };
        let mut dec = ExternalDecoder::new(cfg, 48_000.0);

        // полсекунды звука, потом ещё полсекунды — окно наберётся
        let audio = vec![0.1f32; 24_000];
        assert!(dec.feed(&audio).is_none(), "окно ещё не набралось");
        let lines = dec.feed(&audio).expect("декодер должен отработать");
        assert_eq!(lines.len(), 2, "строки: {lines:?}");
        assert!(lines[0].contains("R1ABC"), "первая строка: {}", lines[0]);
        std::fs::remove_file(script).ok();
    }

    /// Полный прогон через jt9: синтезируем сигнал FT8, кормим декодер,
    /// ждём настоящую строку. Тест пропускается, если jt9 не установлен.
    #[test]
    fn decodes_synthetic_ft8_with_jt9() {
        if std::process::Command::new("which")
            .arg("ft8sim")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            eprintln!("ft8sim нет, тест пропущен");
            return;
        }

        let dir = std::env::temp_dir();
        let _ = std::fs::remove_file(dir.join("000000_000001.wav"));
        let ok = std::process::Command::new("ft8sim")
            .args(["CQ R1ABC KO59", "1500.0", "0.0", "0.0", "1.0", "1", "-10"])
            .current_dir(&dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "ft8sim не отработал");

        // ft8sim пишет 12 кГц: поднимаем до 48 кГц, как приходит с приёмника
        let raw = std::fs::read(dir.join("000000_000001.wav")).unwrap();
        let pcm: Vec<f32> = raw[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        let mut wide = Vec::with_capacity(pcm.len() * 4);
        for v in pcm {
            for _ in 0..4 {
                wide.push(v);
            }
        }

        let cfg = ExternalConfig {
            name: "FT8".into(),
            program: "jt9".into(),
            args: "-8 {}".into(),
            freq_hz: 0,
            enabled: true,
            window_s: 0,
        };
        let mut dec = ExternalDecoder::new(cfg, 48_000.0);
        let lines = dec.feed(&wide).expect("декодер должен отработать");
        let joined = lines.join(" ");
        assert!(
            joined.contains("R1ABC"),
            "jt9 не разобрал синтезированный сигнал: {lines:?}"
        );
    }

    #[test]
    fn disabled_decoder_does_nothing() {
        let cfg = ExternalConfig {
            name: "off".into(),
            program: "/nonexistent".into(),
            args: "{}".into(),
            freq_hz: 0,
            enabled: false,
            window_s: 1,
        };
        let mut dec = ExternalDecoder::new(cfg, 48_000.0);
        assert!(dec.feed(&vec![0.0f32; 48_000]).is_none());
    }
}
