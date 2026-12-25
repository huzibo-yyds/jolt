//! AppleSMC IOKit interface for reading power and battery temperature sensors.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;

use core_foundation_sys::dictionary::{CFDictionaryRef, CFMutableDictionaryRef};

const SMC_KEY_FLT: u32 = u32::from_be_bytes(*b"flt ");

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const i8) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingServices(
        mainPort: u32,
        matching: CFDictionaryRef,
        existing: *mut u32,
    ) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IORegistryEntryGetName(entry: u32, name: *mut i8) -> i32;
    fn IOServiceOpen(device: u32, a: u32, b: u32, c: *mut u32) -> i32;
    fn IOServiceClose(conn: u32) -> i32;
    fn IOObjectRelease(obj: u32) -> u32;
    fn IOConnectCallStructMethod(
        conn: u32,
        selector: u32,
        ival: *const c_void,
        isize: usize,
        oval: *mut c_void,
        osize: *mut usize,
    ) -> i32;
    fn mach_task_self() -> u32;
}

#[repr(C)]
#[derive(Debug, Default)]
struct KeyDataVer {
    major: u8,
    minor: u8,
    build: u8,
    reserved: u8,
    release: u16,
}

#[repr(C)]
#[derive(Debug, Default)]
struct PLimitData {
    version: u16,
    length: u16,
    cpu_p_limit: u32,
    gpu_p_limit: u32,
    mem_p_limit: u32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct KeyInfo {
    data_size: u32,
    data_type: u32,
    data_attributes: u8,
}

#[repr(C)]
#[derive(Debug, Default)]
struct KeyData {
    key: u32,
    vers: KeyDataVer,
    p_limit_data: PLimitData,
    key_info: KeyInfo,
    result: u8,
    status: u8,
    data8: u8,
    data32: u32,
    bytes: [u8; 32],
}

pub(crate) struct Smc {
    conn: u32,
    keys: HashMap<u32, KeyInfo>,
}

impl Smc {
    pub(crate) fn new() -> Option<Self> {
        let service_name = std::ffi::CString::new("AppleSMC").ok()?;

        unsafe {
            let service = IOServiceMatching(service_name.as_ptr());
            if service.is_null() {
                return None;
            }
            let mut existing = 0u32;
            if IOServiceGetMatchingServices(0, service, &mut existing) != 0 {
                return None;
            }

            let mut conn = 0u32;
            loop {
                let device = IOIteratorNext(existing);
                if device == 0 {
                    break;
                }

                let mut name = [0i8; 128];
                let matched = if IORegistryEntryGetName(device, name.as_mut_ptr()) == 0 {
                    let name_str = std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy();
                    name_str == "AppleSMCKeysEndpoint"
                        && IOServiceOpen(device, mach_task_self(), 0, &mut conn) == 0
                } else {
                    false
                };

                IOObjectRelease(device);

                if matched {
                    IOObjectRelease(existing);
                    return Some(Self {
                        conn,
                        keys: HashMap::new(),
                    });
                }
            }

            IOObjectRelease(existing);
            None
        }
    }

    fn read(&self, input: &KeyData) -> Option<KeyData> {
        let ival = input as *const _ as _;
        let ilen = size_of::<KeyData>();
        let mut oval = KeyData::default();
        let mut olen = size_of::<KeyData>();

        let rs = unsafe {
            IOConnectCallStructMethod(
                self.conn,
                2,
                ival,
                ilen,
                &mut oval as *mut _ as _,
                &mut olen,
            )
        };

        if rs != 0 || oval.result != 0 {
            return None;
        }

        Some(oval)
    }

    fn read_key_info(&mut self, key: &str) -> Option<KeyInfo> {
        let key_fourcc = key_to_fourcc(key)?;
        if let Some(ki) = self.keys.get(&key_fourcc) {
            return Some(*ki);
        }

        let ival = KeyData {
            data8: 9,
            key: key_fourcc,
            ..Default::default()
        };
        let oval = self.read(&ival)?;
        self.keys.insert(key_fourcc, oval.key_info);
        Some(oval.key_info)
    }

    fn read_val_with_info(&mut self, key: &str) -> Option<(KeyInfo, Vec<u8>)> {
        let key_info = self.read_key_info(key)?;
        let key_fourcc = key_to_fourcc(key)?;
        let size = (key_info.data_size as usize).min(32);

        let ival = KeyData {
            data8: 5,
            key: key_fourcc,
            key_info,
            ..Default::default()
        };
        let oval = self.read(&ival)?;

        Some((key_info, oval.bytes[0..size].to_vec()))
    }

    pub(crate) fn read_float(&mut self, key: &str) -> Option<f32> {
        let (info, data) = self.read_val_with_info(key)?;
        if info.data_type == SMC_KEY_FLT && data.len() >= 4 {
            let val = f32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            val.is_finite().then_some(val)
        } else {
            None
        }
    }

    pub(crate) fn read_all_key_names(&mut self) -> Vec<String> {
        let Some((_, count_bytes)) = self.read_val_with_info("#KEY") else {
            return Vec::new();
        };
        if count_bytes.len() < 4 {
            return Vec::new();
        }
        let total = u32::from_be_bytes([
            count_bytes[0],
            count_bytes[1],
            count_bytes[2],
            count_bytes[3],
        ]);

        let mut names = Vec::new();
        for idx in 0..total {
            let ival = KeyData {
                data8: 8,
                data32: idx,
                ..Default::default()
            };
            if let Some(oval) = self.read(&ival) {
                let bytes = oval.key.to_be_bytes();
                if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                    if let Ok(s) = std::str::from_utf8(&bytes) {
                        names.push(s.to_string());
                    }
                }
            }
        }
        names
    }

    /// Read total system power in watts.
    ///
    /// Uses `PSTR` first; on desktop Macs without an internal battery where `PSTR`
    /// may read 0, falls back to `PDTR` and `PD0R`.
    pub(crate) fn read_system_power(&mut self, has_battery: bool) -> Option<f32> {
        let keys: &[&str] = if has_battery {
            &["PSTR"]
        } else {
            &["PSTR", "PDTR", "PD0R"]
        };

        let mut first = None;
        for key in keys {
            if let Some(w) = self.read_float(key) {
                if w > 0.0 {
                    return Some(w);
                }
                first = first.or(Some(w));
            }
        }
        first
    }

    /// Read average battery temperature in Celsius from SMC battery sensors (`TB0T`, `TB1T`, `TB2T`).
    ///
    /// Used on macOS 27 where `AppleSmartBattery` no longer exposes a top-level `Temperature` key.
    pub(crate) fn read_battery_temperature(&mut self) -> Option<f32> {
        let mut sum = 0.0f32;
        let mut count = 0u32;

        for key in ["TB0T", "TB1T", "TB2T"] {
            if let Some(temp) = self.read_float(key) {
                if temp > 0.0 && temp <= 100.0 {
                    sum += temp;
                    count += 1;
                }
            }
        }

        (count > 0).then(|| sum / count as f32)
    }

    /// Read total DRAM power in watts by summing per-die SMC keys (`PZD1`..`PZD9`).
    pub(crate) fn read_dram_power(&mut self, ram_keys: &[String]) -> Option<f32> {
        if ram_keys.is_empty() {
            return None;
        }
        let mut total = 0.0f32;
        for key in ram_keys {
            let val = self.read_float(key)?;
            if val < 0.0 {
                return None;
            }
            total += val;
        }
        Some(total)
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        unsafe {
            IOServiceClose(self.conn);
        }
    }
}

fn key_to_fourcc(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.len() != 4 {
        return None;
    }
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// SMC DRAM power keys, one per die: `PZD1`..`PZD9`.
pub(crate) fn is_ram_power_key(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 4 && &bytes[0..3] == b"PZD" && matches!(bytes[3], b'1'..=b'9')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_ram_power_keys() {
        assert!(is_ram_power_key("PZD1"));
        assert!(is_ram_power_key("PZD9"));
        assert!(!is_ram_power_key("PZD0"));
        assert!(!is_ram_power_key("PZC1"));
        assert!(!is_ram_power_key("PZDT"));
        assert!(!is_ram_power_key("PZD"));
    }

    #[test]
    fn converts_fourcc_keys() {
        assert_eq!(key_to_fourcc("PSTR"), Some(0x5053_5452));
        assert_eq!(key_to_fourcc("TB0T"), Some(0x5442_3054));
        assert_eq!(key_to_fourcc("BAD"), None);
    }
}
