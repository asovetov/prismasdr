//! ОСА103 в режиме SDR-приёмника через libusb.
//!
//! Протокол снят с обмена программы автора и HDSDR (см. ~/proj/osa103/docs/PROTOCOL.md):
//! FTDI FT232R (0403:6001) переводится в bitbang, прибору уходит блок
//! инициализации, затем кадр запуска SDR-режима, после чего это обычная
//! последовательность: синхрослово `aa 0f 55` × 8 + команды и решения АЦП.
//!
//! Что умеем:
//! - перестройка частоты (кадр `00 4a`), без перезапуска;
//! - штатный режим — приёмник: поток 8-битных значений АЦП (real, знак ±1 = ±500 мВ),
//!   он уходит в Призму как квадратура I = value, Q = 0;
//! - режим АА — анализатор антенны: поток свипа (кадры 0x0f с телом P1 и хвостом P3
//!   плюс конфигурационные кадры 0xa5), из него по модели Osa103.exe 3.37 считается Γ,
//!   а из Γ — КСВ, Rs, Xs, |Z|.
//!
//! Блок инициализации не вшит в исходник: путь к нему (data/osa103-sdr-init.bin)
//! берётся из переменной OSA103_INIT или из папки data рядом с программой.

use crate::osa_sdr;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_uint};

// ── минимальные привязки к libusb ────────────────────────────────────────
#[repr(C)]
struct LibusbDevice {
    _p: [u8; 0],
}
#[repr(C)]
struct LibusbDeviceHandle {
    _p: [u8; 0],
}
#[repr(C)]
struct LibusbContext {
    _p: [u8; 0],
}
#[repr(C)]
struct LibusbDeviceDescriptor {
    b_length: u8,
    b_descriptor_type: u8,
    bcd_usb: u16,
    b_device_class: u8,
    b_device_sub_class: u8,
    b_device_protocol: u8,
    b_max_packet_size0: u8,
    id_vendor: u16,
    id_product: u16,
    bcd_device: u16,
    i_manufacturer: u8,
    i_product: u8,
    i_serial_number: u8,
    b_num_configurations: u8,
}

#[link(name = "usb-1.0")]
extern "C" {
    fn libusb_init(ctx: *mut *mut LibusbContext) -> c_int;
    fn libusb_exit(ctx: *mut LibusbContext);
    fn libusb_get_device_list(ctx: *mut LibusbContext, list: *mut *mut *mut LibusbDevice) -> isize;
    fn libusb_free_device_list(list: *mut *mut LibusbDevice, unref: c_int);
    fn libusb_get_device_descriptor(dev: *mut LibusbDevice, desc: *mut LibusbDeviceDescriptor) -> c_int;
    fn libusb_open(dev: *mut LibusbDevice, handle: *mut *mut LibusbDeviceHandle) -> c_int;
    fn libusb_close(handle: *mut LibusbDeviceHandle);
    fn libusb_kernel_driver_active(handle: *mut LibusbDeviceHandle, interface_number: c_int) -> c_int;
    fn libusb_detach_kernel_driver(handle: *mut LibusbDeviceHandle, interface_number: c_int) -> c_int;
    fn libusb_attach_kernel_driver(handle: *mut LibusbDeviceHandle, interface_number: c_int) -> c_int;
    fn libusb_claim_interface(handle: *mut LibusbDeviceHandle, interface_number: c_int) -> c_int;
    fn libusb_release_interface(handle: *mut LibusbDeviceHandle, interface_number: c_int) -> c_int;
    fn libusb_control_transfer(
        handle: *mut LibusbDeviceHandle,
        bm_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        data: *mut u8,
        w_length: u16,
        timeout: c_uint,
    ) -> c_int;
    fn libusb_bulk_transfer(
        handle: *mut LibusbDeviceHandle,
        endpoint: u8,
        data: *mut u8,
        length: c_int,
        actual_length: *mut c_int,
        timeout: c_uint,
    ) -> c_int;
    fn libusb_error_name(code: c_int) -> *const c_char;
    fn libusb_reset_device(handle: *mut LibusbDeviceHandle) -> c_int;
}

// ── D2XX (libftd2xx.so) — тот же драйвер, что использует ExtIO_Osa.dll ──
pub mod d2xx {
    use std::os::raw::{c_char, c_int, c_uchar, c_ulong, c_ushort, c_void};

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, sym: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    pub struct Api {
        pub open: unsafe extern "C" fn(c_int, *mut *mut c_void) -> c_int,
        pub close: unsafe extern "C" fn(*mut c_void) -> c_int,
        pub read: unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong, *mut c_ulong) -> c_int,
        pub write: unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong, *mut c_ulong) -> c_int,
        pub reset_device: unsafe extern "C" fn(*mut c_void) -> c_int,
        pub set_baud_rate: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        pub set_timeouts: unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong) -> c_int,
        pub set_latency_timer: unsafe extern "C" fn(*mut c_void, c_uchar) -> c_int,
        pub set_data_characteristics: unsafe extern "C" fn(*mut c_void, c_uchar, c_uchar, c_uchar) -> c_int,
        pub set_flow_control: unsafe extern "C" fn(*mut c_void, c_ushort, c_uchar, c_uchar) -> c_int,
        pub set_rts: unsafe extern "C" fn(*mut c_void) -> c_int,
        pub set_bit_mode: unsafe extern "C" fn(*mut c_void, c_uchar, c_uchar) -> c_int,
        pub purge: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        pub get_queue_status: unsafe extern "C" fn(*mut c_void, *mut c_ulong) -> c_int,
        pub stop_in_task: unsafe extern "C" fn(*mut c_void) -> c_int,
        pub restart_in_task: unsafe extern "C" fn(*mut c_void) -> c_int,
        pub create_device_info_list: unsafe extern "C" fn(*mut c_ulong) -> c_int,
    }

    fn load_library() -> Option<*mut c_void> {
        for path in [
            "libftd2xx.so.1",
            "libftd2xx.so",
            "/usr/local/lib/libftd2xx.so.1",
            "/usr/lib/libftd2xx.so.1",
            "/usr/lib/x86_64-linux-gnu/libftd2xx.so.1",
            "/opt/osa103/ftdi/libftd2xx.so.1",
        ] {
            let c = std::ffi::CString::new(path).unwrap();
            let h = unsafe { dlopen(c.as_ptr(), RTLD_NOW) };
            if !h.is_null() { return Some(h); }
        }
        None
    }

    fn sym<T: Copy>(h: *mut c_void, name: &str) -> Option<T> {
        let c = std::ffi::CString::new(name).unwrap();
        let p = unsafe { dlsym(h, c.as_ptr()) };
        if p.is_null() { return None; }
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
    }

    pub fn api() -> Option<&'static Api> {
        use std::sync::OnceLock;
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            let h = load_library()?;
            macro_rules! f { ($n:literal, $t:ty) => { sym::<$t>(h, concat!($n, "\0"))? } }
            Some(Api {
                open: f!("FT_Open", _), close: f!("FT_Close", _), read: f!("FT_Read", _),
                write: f!("FT_Write", _), reset_device: f!("FT_ResetDevice", _),
                set_baud_rate: f!("FT_SetBaudRate", _), set_timeouts: f!("FT_SetTimeouts", _),
                set_latency_timer: f!("FT_SetLatencyTimer", _),
                set_data_characteristics: f!("FT_SetDataCharacteristics", _),
                set_flow_control: f!("FT_SetFlowControl", _), set_rts: f!("FT_SetRts", _),
                set_bit_mode: f!("FT_SetBitMode", _), purge: f!("FT_Purge", _),
                get_queue_status: f!("FT_GetQueueStatus", _), stop_in_task: f!("FT_StopInTask", _),
                restart_in_task: f!("FT_RestartInTask", _),
                create_device_info_list: f!("FT_CreateDeviceInfoList", _),
            })
        }).as_ref()
    }
}

/// Прибор через libftd2xx.so: те же вызовы в том же порядке, что делает ExtIO_Osa.dll.
pub struct Ftdi {
    h: *mut std::os::raw::c_void,
}
unsafe impl Send for Ftdi {}
unsafe impl Sync for Ftdi {}

impl Ftdi {
    pub fn available() -> bool {
        d2xx::api().is_some()
    }
    pub fn open(index: usize) -> Result<Ftdi, String> {
        let a = d2xx::api().ok_or("libftd2xx.so не найдена")?;
        let mut h: *mut std::os::raw::c_void = std::ptr::null_mut();
        let rc = unsafe { (a.open)(index as c_int, &mut h) };
        if rc != 0 { return Err(format!("FT_Open({index}) = {rc}")); }
        Ok(Ftdi { h })
    }
    pub fn reset(&self) { let a = d2xx::api().unwrap(); unsafe { (a.reset_device)(self.h); } }
    pub fn set_baud(&self, baud: u32) { let a = d2xx::api().unwrap(); unsafe { (a.set_baud_rate)(self.h, baud as _); } }
    pub fn set_timeouts(&self, r: u32, w: u32) { let a = d2xx::api().unwrap(); unsafe { (a.set_timeouts)(self.h, r as _, w as _); } }
    pub fn set_latency(&self, ms: u8) { let a = d2xx::api().unwrap(); unsafe { (a.set_latency_timer)(self.h, ms); } }
    pub fn set_chars_8n1(&self) { let a = d2xx::api().unwrap(); unsafe { (a.set_data_characteristics)(self.h, 8, 0, 0); } }
    pub fn set_flow_none(&self) { let a = d2xx::api().unwrap(); unsafe { (a.set_flow_control)(self.h, 0, 0, 0); } }
    pub fn set_rts(&self) { let a = d2xx::api().unwrap(); unsafe { (a.set_rts)(self.h); } }
    pub fn set_bitmode(&self, mask: u8, mode: u8) -> c_int {
        let a = d2xx::api().unwrap(); unsafe { (a.set_bit_mode)(self.h, mask, mode) }
    }
    pub fn purge(&self, mask: u32) { let a = d2xx::api().unwrap(); unsafe { (a.purge)(self.h, mask as _); } }
    pub fn stop_in_task(&self) { let a = d2xx::api().unwrap(); unsafe { (a.stop_in_task)(self.h); } }
    pub fn restart_in_task(&self) { let a = d2xx::api().unwrap(); unsafe { (a.restart_in_task)(self.h); } }
    pub fn queue(&self) -> u32 {
        let a = d2xx::api().unwrap();
        let mut n: std::os::raw::c_ulong = 0;
        unsafe { (a.get_queue_status)(self.h, &mut n); }
        n as u32
    }
    pub fn write(&self, data: &[u8]) -> Result<usize, String> {
        let a = d2xx::api().unwrap();
        let mut done: std::os::raw::c_ulong = 0;
        let rc = unsafe { (a.write)(self.h, data.as_ptr() as *mut _, data.len() as _, &mut done) };
        if rc != 0 { return Err(format!("FT_Write = {rc}")); }
        Ok(done as usize)
    }
    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, String> {
        let a = d2xx::api().unwrap();
        self.set_timeouts(timeout_ms, 500);
        let mut got: std::os::raw::c_ulong = 0;
        let rc = unsafe { (a.read)(self.h, buf.as_mut_ptr() as *mut _, buf.len() as _, &mut got) };
        if rc == 2 { return Ok(0); } // FT_TIMEOUT
        if rc != 0 { return Err(format!("FT_Read = {rc}")); }
        Ok(got as usize)
    }
    /// OpenHW (0x40f598): ResetDevice, baud 3 000 000, таймауты 500/500, latency 2,
    /// затем 8N1, flow none, DTR/RTS.
    pub fn openhw(&self) {
        self.reset();
        self.set_baud(3_000_000);
        self.set_timeouts(500, 500);
        self.set_latency(2);
        self.set_chars_8n1();
        self.set_flow_none();
        self.set_rts();
        self.set_rts();
    }
    /// StartHW (0x40c09c) как в обмене HDSDR по usbmon.
    pub fn start_hw(&self, fw: &[u8], log: bool) -> Result<(), String> {
        self.set_latency(1);
        self.set_bitmode(0x85, 1);
        for (b, gap) in [(0x00u8, 10u64), (0x80, 20), (0x00, 15), (0x80, 50)] {
            self.write(&[b])?;
            std::thread::sleep(std::time::Duration::from_millis(gap));
        }
        let mut buf = Vec::with_capacity(16384);
        let t = std::time::Instant::now();
        for &byte in fw {
            for bit in (0..8).rev() {
                let v = (byte >> bit) & 1;
                buf.push(0x80 | v);
                buf.push(0x84 | v);
                if buf.len() == 16384 {
                    self.write(&buf)?;
                    buf.clear();
                }
            }
        }
        if !buf.is_empty() { self.write(&buf)?; }
        if log { eprintln!("d2xx: заливка {:?}", t.elapsed()); }
        let mut tail = Vec::with_capacity(128);
        for _ in 0..64 { tail.push(0x85); tail.push(0x81); }
        self.write(&tail)?;
        std::thread::sleep(std::time::Duration::from_millis(1));
        self.set_latency(1);
        self.set_bitmode(0x05, 1);
        std::thread::sleep(std::time::Duration::from_millis(1));
        for (b, gap) in [(0x00u8, 10u64), (0x80, 20), (0x00, 15), (0x80, 50)] {
            self.write(&[b])?;
            std::thread::sleep(std::time::Duration::from_millis(gap));
        }
        self.stop_in_task();
        self.set_bitmode(0x00, 0);
        self.purge(1);
        self.restart_in_task();
        self.write(&[0xa5, 0x00, 0x00])?;
        Ok(())
    }
}
impl Drop for Ftdi {
    fn drop(&mut self) { if let Some(a) = d2xx::api() { unsafe { (a.close)(self.h); } } }
}

const VID: u16 = 0x0403;
const PID: u16 = 0x6001;
const EP_OUT: u8 = 0x02;
const EP_IN: u8 = 0x81;
const LIBUSB_ERROR_TIMEOUT: c_int = -7;

fn err_name(rc: c_int) -> String {
    unsafe {
        let p = libusb_error_name(rc);
        if p.is_null() {
            format!("ошибка {rc}")
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

/// Часы синтезатора: шаг DDS = f · 2^32 / 200 МГц.
pub const CLOCK_HZ: f64 = 200_000_000.0;
/// Частота потока ОСА103 в режиме SDR: измерено на живом приборе 55,2 тыс.
/// пар (I, Q) в секунду (кадр 00 04 = 1024 пары, ~54 кадра/с). По документации
/// ExtIO сетки 48/50/62,5/65 кГц — наш прибор отдаёт ~55,2 квыб/с.
/// Ставка важна для звука (ресемплинг к 48 кГц) и шкалы панорамы (±27,6 кГц).
pub const SAMPLE_RATE: u32 = 65_104;
/// Диапазон перестройки приёмника. Слово настройки NCO в кадре режима
/// рассчитано на полную шкалу 200 МГц (2³¹ ↔ 100 МГц), выше оно насыщается
/// в 0xFFFFFFFF, и прибор отдаёт мусор (столбы, зеркала, периодичность).
/// Паспорт — 4 Гц…350 МГц, но выше 100 МГц прибор работает в высших зонах
/// Найквиста, и без внешнего полосового фильтра там видны побочные каналы
/// (паспорт это отдельно оговаривает). Фильтра у нас нет, поэтому в
/// интерфейсе держим 200 МГц: всё до двойки включительно работает чисто
/// (замер на 145,5 МГц: симметрия −0,035), а выше — не обещаем.
/// Проверено на 433,5 МГц: вне диапазона прибор отдаёт узор из столбов.
pub const FREQ_MIN_HZ: u32 = 50_000;
pub const FREQ_MAX_HZ: u32 = 200_000_000;

/// Строки прибора (Product, SerialNumber) из /sys/kernel/debug/usb/devices.
pub fn usb_strings() -> Option<(String, String)> {
    let rd = std::fs::read_dir("/sys/bus/usb/devices").ok()?;
    for ent in rd.flatten() {
        let p = ent.path();
        let vid = std::fs::read_to_string(p.join("idVendor")).unwrap_or_default();
        if vid.trim() != format!("{VID:04x}") {
            continue;
        }
        let pid = std::fs::read_to_string(p.join("idProduct")).unwrap_or_default();
        if pid.trim() != format!("{PID:04x}") {
            continue;
        }
        let serial = std::fs::read_to_string(p.join("serial")).unwrap_or_default().trim().to_string();
        let product = std::fs::read_to_string(p.join("product")).unwrap_or_default().trim().to_string();
        let product = if product.is_empty() { "OSA103".to_string() } else { product };
        return Some((product, serial));
    }
    None
}

/// Есть ли на шине ОСА103 (FT232R 0403:6001). Нужно, когда в настройках выбран
/// источник osa, а свистка RTL-SDR нет: перечисление rtl-sdr тогда пусто, но
/// ОСА103 есть.
///
/// sysfs `/sys/bus/usb/devices` читается без прав (в отличие от debugfs, куда
/// обычному пользователю закрыт доступ, — на этом детект раньше молчал).
pub fn present() -> bool {
    let Ok(rd) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return false;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let vid = std::fs::read_to_string(p.join("idVendor")).unwrap_or_default();
        if vid.trim() != format!("{VID:04x}") {
            continue;
        }
        let pid = std::fs::read_to_string(p.join("idProduct")).unwrap_or_default();
        if pid.trim() == format!("{PID:04x}") {
            return true;
        }
    }
    false
}

/// Открытый прибор.
pub struct Osa {
    ctx: *mut LibusbContext,
    dev: *mut LibusbDeviceHandle,
    detached: bool,
}

// Хэндл используется одним потоком за раз (открытие, чтение, закрытие под Mutex в сервере).
unsafe impl Send for Osa {}
unsafe impl Sync for Osa {}

impl Drop for Osa {
    fn drop(&mut self) {
        if self.dev.is_null() {
            return;
        }
        unsafe {
            libusb_release_interface(self.dev, 0);
            if self.detached {
                libusb_attach_kernel_driver(self.dev, 0);
            }
            libusb_close(self.dev);
            if !self.ctx.is_null() {
                libusb_exit(self.ctx);
            }
        }
    }
}

pub fn sleep_pub(ms: f64) { sleep_ms(ms) }
fn sleep_ms(ms: f64) {
    if ms > 0.0 {
        std::thread::sleep(std::time::Duration::from_secs_f64(ms / 1000.0));
    }
}

impl Osa {
    pub fn open(index: usize) -> Result<Osa, String> {
        let mut ctx: *mut LibusbContext = std::ptr::null_mut();
        if unsafe { libusb_init(&mut ctx) } < 0 {
            return Err("libusb не инициализировался".into());
        }
        let mut list: *mut *mut LibusbDevice = std::ptr::null_mut();
        let n = unsafe { libusb_get_device_list(ctx, &mut list) };
        let mut target: *mut LibusbDevice = std::ptr::null_mut();
        let mut found = 0usize;
        if n > 0 {
            for i in 0..n as usize {
                let dev = unsafe { *list.add(i) };
                let mut desc: LibusbDeviceDescriptor = unsafe { std::mem::zeroed() };
                if unsafe { libusb_get_device_descriptor(dev, &mut desc) } < 0 {
                    continue;
                }
                if desc.id_vendor == VID && desc.id_product == PID {
                    if found == index {
                        target = dev;
                        break;
                    }
                    found += 1;
                }
            }
        }
        if target.is_null() {
            if n > 0 {
                unsafe { libusb_free_device_list(list, 1) };
            }
            unsafe { libusb_exit(ctx) };
            return Err(format!("ОСА103 #{index} не найден на шине USB"));
        }
        let mut dev: *mut LibusbDeviceHandle = std::ptr::null_mut();
        let rc = unsafe { libusb_open(target, &mut dev) };
        unsafe { libusb_free_device_list(list, 1) };
        if rc < 0 {
            unsafe { libusb_exit(ctx) };
            return Err(format!("ОСА103 не открылся: {} (нет прав на USB? правило udev)", err_name(rc)));
        }
        let mut detached = false;
        if unsafe { libusb_kernel_driver_active(dev, 0) } == 1 {
            if unsafe { libusb_detach_kernel_driver(dev, 0) } == 0 {
                detached = true;
            }
        }
        let rc = unsafe { libusb_claim_interface(dev, 0) };
        if rc < 0 {
            unsafe {
                if detached {
                    libusb_attach_kernel_driver(dev, 0);
                }
                libusb_close(dev);
                libusb_exit(ctx);
            }
            return Err(format!("интерфейс ОСА103 занят: {}", err_name(rc)));
        }
        Ok(Osa { ctx, dev, detached })
    }

    pub fn ctl_pub(&self, req: u8, val: u16) -> c_int {
        self.ctl(req, val)
    }

    fn ctl(&self, req: u8, val: u16) -> c_int {
        unsafe { libusb_control_transfer(self.dev, 0x40, req, val, 0, std::ptr::null_mut(), 0, 2000) }
    }

    /// Управляющий запрос с ненулевым wIndex (в libusb после claim_interface
    /// wIndex должен быть номером интерфейса, как в usbmon-захвате: 40 0b 0185 0000).
    pub fn ctl_index(&self, req: u8, val: u16, index: u16) -> c_int {
        unsafe { libusb_control_transfer(self.dev, 0x40, req, val, index, std::ptr::null_mut(), 0, 2000) }
    }

    /// Управляющая передача с данными (bmRequestType 0x40).
    pub fn ctl_out(&self, req: u8, val: u16, index: u16, data: &[u8]) -> c_int {
        unsafe {
            libusb_control_transfer(
                self.dev,
                0x40,
                req,
                val,
                index,
                data.as_ptr() as *mut u8,
                data.len() as u16,
                2000,
            )
        }
    }

    fn bulk_out(&self, data: &[u8]) -> Result<(), String> {
        let mut done: c_int = 0;
        let rc = unsafe {
            libusb_bulk_transfer(self.dev, EP_OUT, data.as_ptr() as *mut u8, data.len() as c_int, &mut done, 2000)
        };
        if rc < 0 {
            return Err(format!("запись в ОСА103: {}", err_name(rc)));
        }
        Ok(())
    }

    /// Один вызов чтения: (сколько байт, таймаут ли). Таймаут — не ошибка.
    pub fn read_chunk(&self, buf: &mut [u8], timeout_ms: c_uint) -> Result<(usize, bool), String> {
        let mut done: c_int = 0;
        let rc = unsafe {
            libusb_bulk_transfer(self.dev, EP_IN, buf.as_mut_ptr(), buf.len() as c_int, &mut done, timeout_ms)
        };
        if rc == LIBUSB_ERROR_TIMEOUT {
            return Ok((0, true));
        }
        if rc < 0 {
            return Err(format!("чтение ОСА103: {}", err_name(rc)));
        }
        Ok((done as usize, false))
    }

    /// Сброс USB-устройства (LIBUSB: порт снимет и заново подаст питание на FT232R).
    /// Нужен, когда прибор завис после перетыкания.
    pub fn reset_usb(&self) -> Result<(), String> {
        let rc = unsafe { libusb_reset_device(self.dev) };
        if rc < 0 { return Err(format!("сброс ОСА103: {}", err_name(rc))); }
        Ok(())
    }

    /// Второй указатель на тот же хэндл (для потока чтения; закрывает только последний владелец).
    pub fn dup(&self) -> Osa {
        Osa { ctx: std::ptr::null_mut(), dev: self.dev, detached: false }
    }

    /// Открыть первый попавшийся ОСА103 (0403:6001).
    pub fn open_all() -> Result<Osa, String> {
        // Osa::open требует номер; ищем по дескриптору
        // Общий контекст libusb (NULL): его можно использовать из нескольких потоков одновременно.
        let mut ctx: *mut LibusbContext = std::ptr::null_mut();
        if unsafe { libusb_init(&mut ctx) } < 0 {
            return Err("libusb не инициализировался".into());
        }
        let mut list: *mut *mut LibusbDevice = std::ptr::null_mut();
        let n = unsafe { libusb_get_device_list(ctx, &mut list) };
        let mut target: *mut LibusbDevice = std::ptr::null_mut();
        if n > 0 {
            for i in 0..n as usize {
                let dev = unsafe { *list.add(i) };
                let mut desc: LibusbDeviceDescriptor = unsafe { std::mem::zeroed() };
                if unsafe { libusb_get_device_descriptor(dev, &mut desc) } < 0 { continue; }
                if desc.id_vendor == VID && desc.id_product == PID { target = dev; break; }
            }
        }
        if target.is_null() {
            if n > 0 { unsafe { libusb_free_device_list(list, 1) }; }
            return Err("ОСА103 не найден на шине USB".into());
        }
        let mut dev: *mut LibusbDeviceHandle = std::ptr::null_mut();
        let rc = unsafe { libusb_open(target, &mut dev) };
        unsafe { libusb_free_device_list(list, 1) };
        if rc < 0 { unsafe { libusb_exit(ctx) }; return Err(format!("ОСА103 не открылся: {}", err_name(rc))); }
        let mut detached = false;
        if unsafe { libusb_kernel_driver_active(dev, 0) } == 1 {
            if unsafe { libusb_detach_kernel_driver(dev, 0) } == 0 { detached = true; }
        }
        let rc = unsafe { libusb_claim_interface(dev, 0) };
        if rc < 0 {
            unsafe { if detached { libusb_attach_kernel_driver(dev, 0); } libusb_close(dev); libusb_exit(ctx); }
            return Err(format!("интерфейс ОСА103 занят: {}", err_name(rc)));
        }
        Ok(Osa { ctx, dev, detached })
    }

    /// Полная инициализация SDR как в ExtIO_Osa.dll 3.10 (StartHW → 0x40c09c):
    /// открытый FT232R (после OpenHW: сброс, baud 3 Мбит, latency 2) переводится
    /// в bitbang 0x85, заливается битстрим ПЛИС из DLL, затем чип возвращается
    /// в обычный режим и вызывающий шлёт `a5 00 00`.
    pub fn start_sdr(&self, fw: &[u8]) -> Result<(), String> {
        self.start_sdr_raw(fw, 6)?;
        // Пара пустых чтений, как после D2XX Purge в захвате.
        let mut tmp = [0u8; 64];
        for _ in 0..2 {
            let _ = self.read_chunk(&mut tmp, 50);
        }
        Ok(())
    }

    /// StartHW (0x40c09c): SetBitMode(0x85,1) → 00/80/00/80 с паузами → заливка
    /// битстрима (байт → 16 байт bitbang) → 64 пары 85 81 → SetBitMode(05,1) →
    /// SetBitMode(05,0) (выход в обычный UART) → `n_purge` очисток RX.
    pub fn start_sdr_raw(&self, fw: &[u8], n_purge: usize) -> Result<(), String> {
        self.ctl(0x0b, 0x0185);
        for (b, gap) in [(0x00u8, 10.0), (0x80, 20.0), (0x00, 15.0), (0x80, 50.0)] {
            self.write_raw(&[b])?;
            sleep_ms(gap);
        }
        // Заливка: каждый байт → 16 байт (биты от старшего, как в usbmon: для 0xff
        // идут пары 81 85, для 0x00 — 80 84).
        let mut buf = Vec::with_capacity(16384);
        for &byte in fw {
            for bit in (0..8).rev() {
                let v = (byte >> bit) & 1;
                buf.push(0x80 | v);
                buf.push(0x84 | v);
                if buf.len() == 16384 {
                    self.bulk_out(&buf)?;
                    buf.clear();
                }
            }
        }
        if !buf.is_empty() {
            self.bulk_out(&buf)?;
        }
        // 64 пары 85 81 (0x40c3d6..).
        let mut tail = Vec::with_capacity(128);
        for _ in 0..64 {
            tail.push(0x85);
            tail.push(0x81);
        }
        self.write_raw(&tail)?;
        // Выход из bitbang: SetBitMode(0x05, 1), затем SetBitMode(0x05, 0).
        sleep_ms(1.0);
        self.ctl(0x0b, 0x0105);
        sleep_ms(0.2);
        self.ctl(0x0b, 0x0005);
        // D2XX StopInTask + Purge(RX) + RestartInTask = 6 × SIO_RESET_PURGE_RX.
        self.purge_rx(n_purge);
        Ok(())
    }

    /// Отправить кадр (маркер отдельно, затем тело) — как делает DLL: две
    /// последовательные bulk-посылки, маркер 25 байт и кадр следом.
    pub fn send_body(&self, body: &[u8]) -> Result<(), String> {
        self.bulk_out(&osa_sdr::MARKER)?;
        sleep_ms(0.5);
        self.bulk_out(body)
    }

    /// Перестройка: маркер + 78-байтный кадр 0x4a.
    /// Записать сырые байты в bulk OUT (команда `a5 00 00`, битстрим и т. п.).
    pub fn write_raw(&self, data: &[u8]) -> Result<(), String> {
        self.bulk_out(data)
    }

    /// Предусилитель приёма 14 дБ: переписываем стартовый кадр целиком,
    /// отдельной команды у прибора нет.
    pub fn set_preamp(&self, on: bool) -> Result<(), String> {
        self.bulk_out(&osa_sdr::start_frame_with(on))
    }

    pub fn set_freq_sdr(&self, hz: u32) -> Result<(), String> {
        self.bulk_out(&osa_sdr::MARKER)?;
        sleep_ms(0.5);
        self.bulk_out(&osa_sdr::pack(&osa_sdr::freq_body(hz)))
    }

    /// Открытие по OpenHW (0x40f598): FT_ResetDevice, FT_SetBaudRate(3 000 000),
    /// FT_SetTimeouts(500,500) — у нас это таймаут transfer, — FT_SetLatencyTimer(2),
    /// и при флаге ini ещё 8N1 / flow none / DTR+RTS. В захвате usbmon это:
    /// 40 00 0000, 6 × 40 00 0001, 40 03 0000 (D2XX сам знает скорость из FT_SetBaudRate),
    /// 40 09 0002, 40 04 0008, 40 02 0000, 40 01 0202 ×2.
    pub fn ftdi_prepare_openhw(&self) -> Result<(), String> {
        self.ctl(0x00, 0x0000);
        sleep_ms(10.0);
        self.purge_rx(6);
        // Скорость 3 000 000: FT232R считает 48 МГц/16/divisor → divisor = 1;
        // libftdi пишет в wValue младшие 14 бит делителя, для 3 Мбит/с — 1.
        // В захватах D2XX пишет 40 03 0000 (divisor 0 = максимальная/3 Мбит);
        // проверено на железе: с делителем 0 плата отвечает 5a 02, с 1 — нет.
        self.ctl(0x03, 0x0000);
        self.ctl(0x09, 0x0002);
        self.ctl(0x04, 0x0008);
        self.ctl(0x02, 0x0000);
        self.ctl(0x01, 0x0202);
        self.ctl(0x01, 0x0202);
        Ok(())
    }

    /// Опустошить RX FIFO FT232R (SIO_RESET_REQUEST, SIO_RESET_PURGE_RX = 1),
    /// как D2XX Purge(1) в конце заливки ПЛИС.
    pub fn purge_rx(&self, times: usize) {
        for _ in 0..times {
            self.ctl(0x00, 0x0001);
        }
    }
}

// ── режим АА: поток свипа 11220/257 и модель Γ ───────────────────────────
/// CRC-16/MODBUS (init 0xffff): по «тип + payload + CRC» итог 0.
pub fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xffff;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xa001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

const SYNC: [u8; 24] = [
    0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa,
    0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55,
];

/// Кадр потока свипа: тип 0x0f (данные: P1 11000 + P3 192) или 0xa5 (конфиг, 229).
#[derive(Clone)]
pub struct SweepFrame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

/// Парсер потока: sync(24) + 00 + тип + payload + CRC16(LE).
#[derive(Default)]
pub struct SweepParser {
    buf: Vec<u8>,
    pub bad_crc: usize,
    pub data_frames: usize,
    pub cfg_frames: usize,
}

impl SweepParser {
    pub fn feed(&mut self, data: &[u8], mut on_frame: impl FnMut(&SweepFrame)) {
        self.buf.extend_from_slice(data);
        loop {
            if self.buf.len() < 26 {
                return;
            }
            if self.buf[..24] != SYNC {
                // ищем следующее синхрослово
                match self.find_sync() {
                    Some(p) => {
                        self.buf.drain(..p);
                        continue;
                    }
                    None => {
                        let keep = 23.min(self.buf.len());
                        let cut = self.buf.len() - keep;
                        self.buf.drain(..cut);
                        return;
                    }
                }
            }
            let kind = self.buf[25];
            let plen = match kind {
                0x0f => 11000 + 192,
                0xa5 => 229,
                _ => {
                    self.buf.drain(..1);
                    continue;
                }
            };
            let total = 26 + plen + 2;
            if self.buf.len() < total {
                return;
            }
            let frame: Vec<u8> = self.buf.drain(..total).collect();
            let crc = u16::from_le_bytes([frame[total - 2], frame[total - 1]]);
            let calc = crc16_modbus(&frame[25..total - 2]);
            if calc != crc {
                self.bad_crc += 1;
                continue;
            }
            if kind == 0x0f {
                self.data_frames += 1;
            } else {
                self.cfg_frames += 1;
            }
            on_frame(&SweepFrame { kind, payload: frame[26..26 + plen].to_vec() });
        }
    }
    fn find_sync(&self) -> Option<usize> {
        self.buf.windows(24).position(|w| w == SYNC)
    }
}

/// Состояние накопления свипа между кадрами (как глобалы Osa103.exe).
pub struct GammaState {
    pub adc: usize,
    pos: usize,
    prefix: usize,
    pub re: [f64; SWEEP_POINTS],
    pub im: [f64; SWEEP_POINTS],
}

pub const SWEEP_POINTS: usize = 2000;

impl Default for GammaState {
    fn default() -> Self {
        GammaState { adc: 0, pos: 0, prefix: 0, re: [1e30; SWEEP_POINTS], im: [1e30; SWEEP_POINTS] }
    }
}

fn sign21(v: u32) -> i32 {
    (v & 0x1fffff) as i32 - if v & 0x100000 != 0 { 0x200000 } else { 0 }
}

struct GammaCore {
    re: Vec<f64>,
    im: Vec<f64>,
    adc: usize,
    pos: usize,
    ok: bool,
}

/// Ядро кадра 0x0f без состояния: распаковка P1, длины из хвоста P3, Γ на [0, adc).
fn gamma_core(p1: &[u8], p3: &[u8]) -> GammaCore {
    const RING: usize = 4000;
    const HALF: usize = RING / 2;
    const NONE: u32 = 0x7fff_ffff;
    let mut c = GammaCore { re: vec![1e30; HALF], im: vec![1e30; HALF], adc: 0, pos: 0, ok: false };
    let flags = p3[0x1e];
    let f2 = (flags >> 2) & 1 == 1;
    let f3 = (flags >> 3) & 1 == 1;
    let f4 = (flags >> 4) & 1 == 1;
    let aec = p3[1] >> 7;
    let af0: u32 = if p3[1] & 0x40 != 0 { 1u32 << (p3[0x15] & 0x1f) } else { 1 };
    let ae8 = (p3[0x1f] >> 2) & 1;
    let af8 = (p3[4] >> 2) & 1;
    let k1 = p3[0] & 1;
    let k2 = (p3[0] >> 1) & 1;
    if af8 != 1 {
        return c; // af8 = 2 (rotate) и 0 не моделируем
    }
    let mut pos = (p3[0x28] as usize) | ((p3[0x29] as usize) << 8);
    if aec != 0 || af0 > 1 {
        pos /= 2;
    }
    let block = if p3[0xab] & 0x20 != 0 { p3[0x21] as usize } else { 0 };
    if block != 0 {
        pos = pos / block * block;
    }
    c.pos = pos;
    let mut a = vec![NONE; RING];
    let mut b = vec![NONE; RING];
    let mut cc = vec![NONE; RING];
    let mut x1 = vec![NONE; RING];
    let mut x2 = vec![NONE; RING];
    let mut x3 = vec![NONE; RING];
    let wrap = |i: usize| (i + 1) % RING;
    let (mut c40, mut ca, mut cb, mut ccc, mut cx1, mut cx2, mut cx3) = (0usize, 0, 0, 0, 0, 0, 0);
    let (mut cnt, mut edi) = (0i32, 0i32);
    let mut esi = 0usize;
    let body = p1.len();
    for _s in 0..RING {
        if esi + 2 > body {
            return c;
        }
        a[c40] = (p1[esi] as u32) << 8;
        esi += 1;
        b[c40] = (p1[esi] as u32) << 8;
        esi += 1;
        cnt += 2;
        if cnt >= 8 {
            if esi >= body {
                return c;
            }
            while cnt > 0 {
                a[ca] += (((p1[esi] >> (8 - cnt)) & 1) as u32) << 7;
                ca = wrap(ca);
                cnt -= 1;
                b[cb] += (((p1[esi] >> (8 - cnt)) & 1) as u32) << 7;
                cb = wrap(cb);
                cnt -= 1;
            }
            esi += 1;
        }
        cc[c40] = NONE;
        x1[c40] = NONE;
        x2[c40] = NONE;
        x3[c40] = NONE;
        edi += if f4 { 0 } else { 2 * f2 as i32 + 2 * f3 as i32 };
        let mut e = edi;
        if e >= 8 {
            edi = 0;
            if esi >= body {
                return c;
            }
            while e > 0 {
                if f2 {
                    cc[ccc] = (((p1[esi] >> (8 - e)) & 1) as u32) << 8;
                    ccc = wrap(ccc);
                    e -= 1;
                }
                if f3 {
                    x1[cx1] = (((p1[esi] >> (8 - e)) & 1) as u32) << 8;
                    cx1 = wrap(cx1);
                    e -= 1;
                    x2[cx2] = (((p1[esi] >> (8 - e)) & 1) as u32) << 8;
                    cx2 = wrap(cx2);
                    e -= 1;
                    x3[cx3] = (((p1[esi] >> (8 - e)) & 1) as u32) << 8;
                    cx3 = wrap(cx3);
                    e -= 1;
                }
            }
            esi += 1;
        }
        c40 = wrap(c40);
    }
    if esi != body {
        return c;
    }
    let mut adc = if k2 == 0 && k1 == 0 {
        0
    } else if k1 == 1 && k2 == 0 {
        pos
    } else if k1 == 0 && k2 == 1 {
        HALF
    } else if ae8 != 0 {
        pos
    } else {
        HALF
    };
    if adc > HALF {
        adc = HALF;
    }
    c.adc = adc;
    let mut saw_none = false;
    for i in 0..adc {
        let p = 2 * i;
        let q = p + 1;
        let d1 = (a[p] << 5).wrapping_add(a[q] >> 4)
            + 4 * (cc[p] == 0x100) as u32
            + 2 * (x1[p] == 0x100) as u32
            + (x2[p] == 0x100) as u32
            + 0x20_0000u32 * (x3[p] == 0x100) as u32;
        let d2 = (b[p] << 5).wrapping_add(b[q] >> 4)
            + 4 * (cc[q] == 0x100) as u32
            + 2 * (x1[q] == 0x100) as u32
            + (x2[q] == 0x100) as u32
            + 0x20_0000u32 * (x3[q] == 0x100) as u32;
        if d1 == NONE || d2 == NONE {
            saw_none = true;
            continue;
        }
        let mut x = sign21(d1) as f64 * (1.0 / 1_048_576.0);
        let mut y = sign21(d2) as f64 * (1.0 / 1_048_576.0);
        if (d1 >> 21) & 1 != 0 {
            x /= 128.0;
            y /= 128.0;
        }
        if (d2 >> 21) & 1 != 0 {
            x *= 0.2;
            y *= 0.2;
        }
        c.re[i] = x;
        c.im[i] = y;
    }
    c.ok = !saw_none;
    c
}

impl GammaState {
    pub fn reset(&mut self) {
        *self = GammaState::default();
    }
    /// Применить кадр 0x0f (тело P1 11000 и хвост P3 192) к состоянию.
    pub fn push(&mut self, p1: &[u8], p3: &[u8]) -> bool {
        if p1.len() < 11000 || p3.len() < 0xc0 {
            return false;
        }
        let c = gamma_core(p1, p3);
        if !c.ok {
            return false;
        }
        let k1 = p3[0] & 1;
        let k2 = (p3[0] >> 1) & 1;
        let ae8 = (p3[0x1f] >> 2) & 1;
        let block = if p3[0xab] & 0x20 != 0 { p3[0x21] as usize } else { 0 };
        let blk = if block != 0 { block } else { 20 };
        let key = k1 == 1 && k2 == 1 && ae8 == 1 && self.adc >= SWEEP_POINTS - blk;
        if c.pos < self.pos {
            self.prefix = 0;
        }
        if key {
            for i in self.prefix..c.adc {
                if c.re[i] < 1e20 {
                    self.re[i] = c.re[i];
                    self.im[i] = c.im[i];
                }
            }
            self.prefix = c.adc;
            self.adc = SWEEP_POINTS;
        } else if k1 == 0 && k2 == 1 {
            for i in 0..SWEEP_POINTS {
                if c.re[i] < 1e20 {
                    self.re[i] = c.re[i];
                    self.im[i] = c.im[i];
                }
            }
            self.prefix = SWEEP_POINTS;
            self.adc = SWEEP_POINTS;
        } else {
            for i in 0..c.adc {
                if c.re[i] < 1e20 {
                    self.re[i] = c.re[i];
                    self.im[i] = c.im[i];
                }
            }
            self.prefix = c.adc;
            self.adc = c.adc;
        }
        self.pos = c.pos;
        self.adc >= SWEEP_POINTS
    }
}

/// Готовое показание анализатора антенны для точки свипа.
#[derive(Clone, Copy, Default, Debug)]
pub struct AaPoint {
    pub re: f64,
    pub im: f64,
    pub swr: f64,
    pub rs: f64,
    pub xs: f64,
}

/// Γ → Z, КСВ, Rs, Xs по формулам Osa103.exe 3.37 (0x43563c, проверено эмулятором).
/// Z = S·(1+Γ)/(1−Γ); КСВ — по M = (Z−S)/(Z+S), который при Z0 = S равен Γ.
pub fn derive_aa(re: f64, im: f64, z0: f64) -> AaPoint {
    let den = (1.0 - re) * (1.0 - re) + im * im;
    let rs = z0 * ((1.0 + re) * (1.0 - re) - im * im) / den;
    let xs = z0 * (2.0 * im) / den;
    let mc = (re * re + im * im).sqrt().clamp(1e-6, 0.9999);
    let swr = (1.0 + mc) / (1.0 - mc);
    AaPoint { re, im, swr, rs, xs }
}

/// Частоты точек свипа АА (Primary, 0.1…100 МГц, лог-шкала 250 точек).
pub fn aa_freqs(start_hz: f64, stop_hz: f64) -> Vec<f64> {
    (0..250)
        .map(|k| start_hz * (stop_hz / start_hz).powf(k as f64 / 249.0))
        .collect()
}

