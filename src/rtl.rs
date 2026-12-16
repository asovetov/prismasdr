//! Перечисление подключённых RTL-SDR.
//!
//! Приём идёт отдельным процессом `rtl_sdr`, поэтому от библиотеки нужен только
//! список приборов: имя и серийник для интерфейса.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int};

extern "C" {
    fn rtlsdr_get_device_count() -> u32;
    fn rtlsdr_get_device_name(index: u32) -> *const c_char;
    fn rtlsdr_get_device_usb_strings(
        index: u32,
        manufact: *mut c_char,
        product: *mut c_char,
        serial: *mut c_char,
    ) -> c_int;
}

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
