//! Спектр из IQ: окно, БПФ, дБ, сдвиг по частоте и усреднение.

use rustfft::{num_complex::Complex32, FftPlanner};

pub struct Spectrum {
    n: usize,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
    window: Vec<f32>,
    /// Сумма отсчётов окна: нужна для нормировки, чтобы тон полной шкалы
    /// читался как 0 дБ, а не как −6.
    window_sum: f32,
    buf: Vec<Complex32>,
    smoothed: Vec<f32>,
    scratch: Vec<Complex32>,
    /// вход — 16-битная квадратура i16 LE (ОСА103), а не 8-битная (RTL-SDR)
    iq16: bool,
}

impl Spectrum {
    pub fn new(n: usize) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(n);
        // окно Ханна: без него пики «расплываются» на соседние бины
        let window = (0..n)
            .map(|i| {
                let x = i as f32 / (n as f32 - 1.0);
                0.5 - 0.5 * (std::f32::consts::TAU * x).cos()
            })
            .collect::<Vec<f32>>();
        let window_sum: f32 = window.iter().sum();
        Self {
            n,
            fft,
            window,
            window_sum,
            buf: vec![Complex32::new(0.0, 0.0); n],
            smoothed: vec![-100.0; n],
            scratch: Vec::new(),
            iq16: false,
        }
    }

    /// Ширина входного потока задаётся приёмником: по длине буфера не угадать
    /// (8-битный RTL-SDR на длинном буфере похож на 16-битный).
    pub fn set_iq16(&mut self, iq16: bool) {
        self.iq16 = iq16;
    }

    /// iq — чередование I,Q: по байту без знака со смещением 127,5 (RTL-SDR,
    /// демо) либо по два байта i16 LE (ОСА103) — по флагу `set_iq16`.
    pub fn compute(&mut self, iq: &[u8]) -> &[f32] {
        // Постоянная составляющая: у дешёвых свистков и в прямой оцифровке
        // в центре стоит игла на весь экран. Вычитаем среднее по блоку.
        let pairs;
        if self.iq16 {
            pairs = (iq.len() / 4).min(self.n);
            let mut sum_i = 0.0f32;
            let mut sum_q = 0.0f32;
            for p in iq[..pairs * 4].chunks_exact(4) {
                sum_i += i16::from_le_bytes([p[0], p[1]]) as f32;
                sum_q += i16::from_le_bytes([p[2], p[3]]) as f32;
            }
            let (dc_i, dc_q) = (sum_i / pairs as f32, sum_q / pairs as f32);
            // защита от мусора (несинхронная порция после перезагрузки
            // прибора): +inf/NaN в логарифме давали -100 дБ или мусорные
            // значения; NaN/бесконечность обнуляем
            for (i, p) in iq[..pairs * 4].chunks_exact(4).enumerate() {
                let mut re = i16::from_le_bytes([p[0], p[1]]) as f32 - dc_i;
                let mut im = i16::from_le_bytes([p[2], p[3]]) as f32 - dc_q;
                if !re.is_finite() { re = 0.0; }
                if !im.is_finite() { im = 0.0; }
                // полная шкала i16 = ±1.0, как у 8-битного потока ((b−127,5)/128).
                // Раньше тут стоял множитель 127,5/32768 — в 127,5 раза (42 дБ)
                // больше, и вся правая половина панорамы ОСА упиралась в потолок
                // упаковки (−20 дБ), выглядела «залитой перегрузом».
                let k = 1.0 / 32768.0;
                self.buf[i] = Complex32::new(re * k * self.window[i], im * k * self.window[i]);
            }
        } else {
            pairs = (iq.len() / 2).min(self.n);
            let mut sum_i = 0.0f32;
            let mut sum_q = 0.0f32;
            for i in 0..pairs {
                sum_i += (iq[i * 2] as f32 - 127.5) / 128.0;
                sum_q += (iq[i * 2 + 1] as f32 - 127.5) / 128.0;
            }
            let (dc_i, dc_q) = if pairs > 0 {
                (sum_i / pairs as f32, sum_q / pairs as f32)
            } else {
                (0.0, 0.0)
            };
            for i in 0..pairs {
                let re = (iq[i * 2] as f32 - 127.5) / 128.0 - dc_i;
                let im = (iq[i * 2 + 1] as f32 - 127.5) / 128.0 - dc_q;
                self.buf[i] = Complex32::new(re * self.window[i], im * self.window[i]);
            }
        }
        for i in pairs..self.n {
            self.buf[i] = Complex32::new(0.0, 0.0);
        }

        self.scratch.clear();
        self.scratch.resize(self.n, Complex32::new(0.0, 0.0));
        self.fft.process_with_scratch(&mut self.buf, &mut self.scratch);

        // переставляем половины: слева отрицательные частоты, справа положительные
        let half = self.n / 2;
        for i in 0..self.n {
            let src = (i + half) % self.n;
            let mag = self.buf[src].norm();
            // Нормируем на сумму окна, а не на число отсчётов: у Ханна
            // сумма половина длины, и тон полной шкалы раньше читался как
            // −6 дБ, а весь спектр был занижен.
            let wsum = if self.window_sum > 0.0 { self.window_sum } else { self.n as f32 };
            let mut db = 20.0 * (mag / wsum).max(1e-9).log10();
            if !db.is_finite() { db = -100.0; }
            // нижний предел — как в 8-битном тракте: тишина АЦП (~-96 дБ в
            // шкале 16-бит) не должна упираться в -120 и уходить в -100 при
            // упаковке; верх не режем — сильные сигналы выше -20 дБ иначе
            // выглядят как «полка»
            db = db.clamp(-100.0, 40.0);
            // усреднение: спокойнее картинка, видны слабые сигналы
            self.smoothed[i] = self.smoothed[i] * 0.72 + db * 0.28;
        }
        &self.smoothed
    }
}

/// Упаковка кадра водопада: тип, номер приёмника, частота, число бинов, бины.
pub fn pack_frame(rx_id: u8, center_hz: u32, rate_hz: u32, bins: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(13 + bins.len());
    out.push(0x01); // тип «спектр»
    out.push(rx_id);
    out.extend_from_slice(&center_hz.to_le_bytes());
    out.extend_from_slice(&rate_hz.to_le_bytes());
    out.extend_from_slice(&(bins.len() as u16).to_le_bytes());
    out.push(0);
    for &db in bins {
        // −110…0 дБ → 0…255. Раньше верх шкалы был −20 дБ, и всё сильнее
        // этого рисовалось сплошным столбом на всю высоту.
        let v = ((db + 110.0) / 110.0 * 255.0).clamp(0.0, 255.0) as u8;
        out.push(v);
    }
    out
}
