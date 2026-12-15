//! Спектр из IQ: окно, БПФ, дБ, сдвиг по частоте и усреднение.

use rustfft::{num_complex::Complex32, FftPlanner};

pub struct Spectrum {
    n: usize,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
    window: Vec<f32>,
    buf: Vec<Complex32>,
    smoothed: Vec<f32>,
    scratch: Vec<Complex32>,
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
            .collect();
        Self {
            n,
            fft,
            window,
            buf: vec![Complex32::new(0.0, 0.0); n],
            smoothed: vec![-120.0; n],
            scratch: Vec::new(),
        }
    }

    pub fn bins(&self) -> usize {
        self.n
    }

    /// iq — чередование I,Q по байту со знаком (как отдаёт RTL-SDR).
    pub fn compute(&mut self, iq: &[u8]) -> &[f32] {
        let pairs = (iq.len() / 2).min(self.n);

        // Постоянная составляющая: у дешёвых свистков и в прямой оцифровке
        // в центре стоит игла на весь экран. Вычитаем среднее по блоку.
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
            let db = 20.0 * (mag / self.n as f32).max(1e-9).log10();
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
        // −100…−20 дБ → 0…255
        let v = ((db + 100.0) / 80.0 * 255.0).clamp(0.0, 255.0) as u8;
        out.push(v);
    }
    out
}
