//! Тонкая привязка к librtlsdr. Только то, что нужно приёмнику.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};

#[repr(C)]
pub struct RtlsdrDev {
    _private: [u8; 0],
}

extern "C" {
    fn rtlsdr_get_device_count() -> u32;
    fn rtlsdr_get_device_name(index: u32) -> *const c_char;
    fn rtlsdr_get_device_usb_strings(
        index: u32,
        manufact: *mut c_char,
        product: *mut c_char,
        serial: *mut c_char,
    ) -> c_int;

    fn rtlsdr_open(dev: *mut *mut RtlsdrDev, index: u32) -> c_int;
    fn rtlsdr_close(dev: *mut RtlsdrDev) -> c_int;

    fn rtlsdr_set_center_freq(dev: *mut RtlsdrDev, freq: u32) -> c_int;
    fn rtlsdr_get_center_freq(dev: *mut RtlsdrDev) -> u32;
    fn rtlsdr_set_sample_rate(dev: *mut RtlsdrDev, rate: u32) -> c_int;
    fn rtlsdr_get_sample_rate(dev: *mut RtlsdrDev) -> u32;

    fn rtlsdr_set_tuner_gain_mode(dev: *mut RtlsdrDev, manual: c_int) -> c_int;
    fn rtlsdr_get_tuner_gains(dev: *mut RtlsdrDev, gains: *mut c_int) -> c_int;
    fn rtlsdr_get_tuner_type(dev: *mut RtlsdrDev) -> c_int;
    fn rtlsdr_set_direct_sampling(dev: *mut RtlsdrDev, on: c_int) -> c_int;
    fn rtlsdr_set_bias_tee(dev: *mut RtlsdrDev, on: c_int) -> c_int;
    fn rtlsdr_set_tuner_gain(dev: *mut RtlsdrDev, gain: c_int) -> c_int;
    fn rtlsdr_set_agc_mode(dev: *mut RtlsdrDev, on: c_int) -> c_int;
    fn rtlsdr_set_freq_correction(dev: *mut RtlsdrDev, ppm: c_int) -> c_int;

    fn rtlsdr_reset_buffer(dev: *mut RtlsdrDev) -> c_int;
    fn rtlsdr_read_async(
        dev: *mut RtlsdrDev,
        cb: Option<ReadCallback>,
        ctx: *mut c_void,
        buf_num: u32,
        buf_len: u32,
    ) -> c_int;
    fn rtlsdr_cancel_async(dev: *mut RtlsdrDev) -> c_int;
    fn rtlsdr_read_sync(
        dev: *mut RtlsdrDev,
        buf: *mut c_void,
        len: c_int,
        n_read: *mut c_int,
    ) -> c_int;
}

/// Колбэк потока: librtlsdr зовёт его из своего потока на каждый буфер.
pub type ReadCallback = extern "C" fn(buf: *mut u8, len: u32, ctx: *mut c_void);

/// Найденный приёмник.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub index: u32,
    pub name: String,
    pub serial: String,
}

fn cstr_or_empty(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string()
}

pub fn devices() -> Vec<DeviceInfo> {
    let count = unsafe { rtlsdr_get_device_count() };
    let mut out = Vec::with_capacity(count as usize);
    for index in 0..count {
        let name = cstr_or_empty(unsafe { rtlsdr_get_device_name(index) });

        let mut manufact = [0 as c_char; 256];
        let mut product = [0 as c_char; 256];
        let mut serial = [0 as c_char; 256];
        let rc = unsafe {
            rtlsdr_get_device_usb_strings(
                index,
                manufact.as_mut_ptr(),
                product.as_mut_ptr(),
                serial.as_mut_ptr(),
            )
        };
        let serial = if rc == 0 {
            cstr_or_empty(serial.as_ptr())
        } else {
            String::new()
        };

        out.push(DeviceInfo {
            index,
            name,
            serial,
        });
    }
    out
}

/// Открытый приёмник. Потокобезопасностью занимается вызывающая сторона:
/// чтение идёт из одного потока, общие настройки — под замком снаружи.
pub struct Device {
    raw: *mut RtlsdrDev,
    /// Поток приёма может быть только один: два одновременных вызова
    /// чтения на одном устройстве роняют libusb с ошибкой мьютекса.
    streaming: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// текущий режим: 0 — тюнер, 2 — прямая оцифровка по ветви Q
    direct: std::sync::atomic::AtomicU8,
}

unsafe impl Send for Device {}
// Управляющие запросы (частота, усиление) идут по отдельному каналу USB и
// штатно выполняются во время потока — так работают все программы для RTL-SDR.
unsafe impl Sync for Device {}

impl Device {
    pub fn open(index: u32) -> Result<Self, String> {
        let mut raw: *mut RtlsdrDev = std::ptr::null_mut();
        let rc = unsafe { rtlsdr_open(&mut raw, index) };
        if rc != 0 || raw.is_null() {
            return Err(format!("rtlsdr_open({index}) → {rc}"));
        }
        Ok(Self {
            raw,
            streaming: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            direct: std::sync::atomic::AtomicU8::new(0),
        })
    }

    /// Частота дискретизации и центр. Возвращает то, что реально встало.
    pub fn configure(&self, center_hz: u32, rate_hz: u32, ppm: i32) -> Result<(u32, u32), String> {
        unsafe {
            if rate_hz > 0 {
                rtlsdr_set_sample_rate(self.raw, rate_hz);
            }
            rtlsdr_set_freq_correction(self.raw, ppm);
            let direct: u8 = if center_hz < 500_000 { 2 } else { 0 };
            rtlsdr_set_direct_sampling(self.raw, direct as i32);
            self.direct.store(direct, std::sync::atomic::Ordering::SeqCst);
            rtlsdr_set_center_freq(self.raw, center_hz);
            rtlsdr_reset_buffer(self.raw);

            let got_freq = rtlsdr_get_center_freq(self.raw);
            let got_rate = rtlsdr_get_sample_rate(self.raw);
            if got_freq == 0 || got_rate == 0 {
                return Err("приёмник не принял настройки".to_string());
            }
            Ok((got_freq, got_rate))
        }
    }

    /// Перестройка с проверкой границ. Возвращает то, что реально встало,
    /// либо ошибку с понятной причиной — молча в тюнер не пишем.
    pub fn set_center(&self, hz: u32) -> Result<u32, String> {
        let (min, max) = self.freq_range();
        if hz < min || hz > max {
            return Err(format!(
                "частота {:.3} МГц вне диапазона приёмника {:.0}–{:.0} МГц",
                hz as f64 / 1e6,
                min as f64 / 1e6,
                max as f64 / 1e6
            ));
        }
        // Ниже 24 МГц тюнер не работает: включаем прямую оцифровку по Q,
        // иначе прибор получает невозможную настройку и уходит с шины.
        use std::sync::atomic::Ordering;
        // Прямую оцифровку включаем только на самых низких частотах. У Blog V4
        // есть свой преобразователь вниз, и тюнер тянет КВ сам: лишние
        // переключения режима этот клон не переживает, обмен по I2C отваливается.
        let direct: u8 = if hz < 500_000 { 2 } else { 0 };
        let prev = self.direct.swap(direct, Ordering::SeqCst);

        unsafe {
            if prev != direct {
                rtlsdr_set_direct_sampling(self.raw, direct as i32);
            }
            // Частоту дискретизации подаём перед каждой настройкой, а не только
            // при смене режима: после неё R828D пересчитывает делители, и без
            // этого ФАПЧ на 1090 МГц не захватывает и чип залипает.
            let rate = rtlsdr_get_sample_rate(self.raw);
            if rate > 0 {
                rtlsdr_set_sample_rate(self.raw, rate);
            }
            // reset_buffer здесь не нужен: его делает сам librtlsdr при запуске
            // потока, а лишний сброс перед настройкой мешает записям в тюнер

            let mut rc = -1;
            for attempt in 0..3 {
                rc = rtlsdr_set_center_freq(self.raw, hz);
                if rc == 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100 + attempt * 150));
                rtlsdr_set_sample_rate(self.raw, rtlsdr_get_sample_rate(self.raw));
            }
            if rc != 0 {
                return Err(format!("тюнер не принял {:.3} МГц", hz as f64 / 1e6));
            }
            Ok(rtlsdr_get_center_freq(self.raw))
        }
    }

    /// Границы настройки, Гц. Отправлять частоту вне их нельзя: тюнер
    /// не переваривает невозможную настройку и отваливается от шины.
    pub fn freq_range(&self) -> (u32, u32) {
        match unsafe { rtlsdr_get_tuner_type(self.raw) } {
            1 => (52_000_000, 2_200_000_000),  // E4000, с провалами внутри
            2 => (22_000_000, 1_100_000_000),  // FC0012
            3 => (22_000_000, 1_100_000_000),  // FC0013
            4 => (37_000_000, 1_100_000_000),  // FC2580
            // R828D: ниже 24 МГц включается прямая оцифровка по ветви Q.
            _ => (500_000, 1_766_000_000),
        }
    }

    /// Допустимые ступени усиления в десятых долях дБ.
    pub fn gains(&self) -> Vec<i32> {
        let count = unsafe { rtlsdr_get_tuner_gains(self.raw, std::ptr::null_mut()) };
        if count <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0 as c_int; count as usize];
        let got = unsafe { rtlsdr_get_tuner_gains(self.raw, buf.as_mut_ptr()) };
        if got <= 0 {
            return Vec::new();
        }
        buf.truncate(got as usize);
        buf
    }

    /// Усиление ставится только ступенью из списка: произвольное значение
    /// тюнер отвергает, и на шину уходит мусорный обмен.
    /// Питание антенны по кабелю: включается только по явной просьбе.
    pub fn set_bias_tee(&self, on: bool) {
        unsafe {
            rtlsdr_set_bias_tee(self.raw, if on { 1 } else { 0 });
        }
    }

    pub fn set_gain(&self, gain_db: f64) {
        unsafe {
            if gain_db < 0.0 {
                rtlsdr_set_tuner_gain_mode(self.raw, 0);
                rtlsdr_set_agc_mode(self.raw, 1);
                return;
            }
            let steps = self.gains();
            let want = (gain_db * 10.0) as i32;
            let nearest = steps
                .iter()
                .copied()
                .min_by_key(|g| (g - want).abs())
                .unwrap_or(want);
            rtlsdr_set_tuner_gain_mode(self.raw, 1);
            if rtlsdr_set_tuner_gain(self.raw, nearest) != 0 {
                rtlsdr_set_tuner_gain_mode(self.raw, 0);
            }
            rtlsdr_set_agc_mode(self.raw, 0);
        }
    }

    /// Асинхронный поток: буферы держит librtlsdr. Синхронное чтение выедало
    /// буфер прибора и роняло дешёвые клоны. Не возвращается до отмены потока.
    pub fn stream(
        &self,
        ctx: *mut c_void,
        cb: ReadCallback,
        read_bytes: u32,
        buffers: u32,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        if self.streaming.swap(true, Ordering::SeqCst) {
            return Err("поток приёма уже идёт — второй запуск запрещён".into());
        }
        // снимаем флаг при любом выходе, включая панику: иначе после сбоя
        // новый поток уже не запустится и водопад замрёт навсегда
        struct Guard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _guard = Guard(&self.streaming);
        let rc = unsafe { rtlsdr_read_async(self.raw, Some(cb), ctx, buffers, read_bytes) };
        if rc != 0 {
            return Err(format!("rtlsdr_read_async → {rc}"));
        }
        Ok(())
    }

    /// Ждёт, пока поток приёма действительно завершится. Без этого
    /// перезапуск потока роняет процесс на мьютексе libusb.
    pub fn wait_stopped(&self, timeout: std::time::Duration) -> bool {
        let until = std::time::Instant::now() + timeout;
        while self.streaming.load(std::sync::atomic::Ordering::SeqCst) {
            if std::time::Instant::now() > until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    pub fn stop(&self) {
        unsafe {
            rtlsdr_cancel_async(self.raw);
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            rtlsdr_close(self.raw);
        }
    }
}
