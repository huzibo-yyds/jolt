use std::ffi::{c_void, CString};
use std::ptr::null_mut;
use std::time::Duration;

use color_eyre::eyre::{eyre, Result};
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::{
    kCFAllocatorDefault, kCFAllocatorNull, CFAllocatorRef, CFGetTypeID, CFRelease, CFTypeRef,
};
use core_foundation_sys::dictionary::{
    CFDictionaryGetTypeID, CFDictionaryGetValue, CFDictionaryRef, CFMutableDictionaryRef,
};
use core_foundation_sys::number::{
    kCFBooleanTrue, kCFNumberFloat64Type, kCFNumberSInt64Type, CFBooleanGetTypeID,
    CFNumberGetTypeID, CFNumberGetValue, CFNumberRef,
};
use core_foundation_sys::string::{
    kCFStringEncodingUTF8, CFStringCreateWithBytesNoCopy, CFStringRef,
};
use starship_battery::units::electric_potential::millivolt;
use starship_battery::units::energy::watt_hour;
use starship_battery::units::power::watt;
use starship_battery::units::ratio::percent;
use starship_battery::units::thermodynamic_temperature::degree_celsius;
use starship_battery::units::time::second;
use starship_battery::{Battery, Manager};

use crate::battery::{BatteryInfo, BatteryProvider};
use crate::macos::smc::Smc;
use crate::types::{BatteryTechnology, ChargeState};

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const i8) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingService(mainPort: u32, matching: CFDictionaryRef) -> u32;
    fn IOObjectRelease(obj: u32) -> u32;
    fn IORegistryEntryCreateCFProperties(
        entry: u32,
        properties: *mut CFMutableDictionaryRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> i32;
}

pub struct MacOSBattery {
    info: BatteryInfo,
    manager: Manager,
    battery: Option<Battery>,
    smc: Option<Smc>,
}

impl BatteryProvider for MacOSBattery {
    fn new() -> Result<Self> {
        let manager = Manager::new()?;
        let smc = Smc::new();
        let mut provider = Self {
            info: BatteryInfo::default(),
            manager,
            battery: None,
            smc,
        };
        provider.refresh()?;
        Ok(provider)
    }

    fn refresh(&mut self) -> Result<()> {
        self.refresh_from_battery_crate()?;
        self.refresh_iokit_extras();
        self.refresh_temperature_fallback();
        Ok(())
    }

    fn info(&self) -> &BatteryInfo {
        &self.info
    }
}

impl MacOSBattery {
    fn refresh_from_battery_crate(&mut self) -> Result<()> {
        if let Some(ref mut bat) = self.battery {
            if self.manager.refresh(bat).is_err() {
                self.battery = None;
            }
        }

        if self.battery.is_none() {
            let bat = self
                .manager
                .batteries()?
                .next()
                .ok_or_else(|| eyre!("No battery found"))??;
            self.battery = Some(bat);
        }

        let battery = self
            .battery
            .as_ref()
            .ok_or_else(|| eyre!("No battery found"))?;

        self.info.charge_percent = battery.state_of_charge().get::<percent>();
        self.info.max_capacity_wh = battery.energy_full().get::<watt_hour>();
        self.info.design_capacity_wh = battery.energy_full_design().get::<watt_hour>();
        self.info.voltage_mv = battery.voltage().get::<millivolt>() as u32;
        self.info.health_percent = battery.state_of_health().get::<percent>();
        self.info.cycle_count = battery.cycle_count();
        self.info.temperature_c = battery.temperature().map(|t| t.get::<degree_celsius>());
        self.info.time_to_full = battery
            .time_to_full()
            .map(|t| Duration::from_secs(t.get::<second>() as u64));
        self.info.time_to_empty = battery
            .time_to_empty()
            .map(|t| Duration::from_secs(t.get::<second>() as u64));

        self.info.state = ChargeState::from(battery.state());

        self.info.vendor = battery.vendor().map(|s| s.to_string());
        self.info.model = battery.model().map(|s| s.to_string());
        self.info.serial_number = battery.serial_number().map(|s| s.to_string());
        self.info.technology = BatteryTechnology::from(battery.technology());
        self.info.energy_wh = battery.energy().get::<watt_hour>();
        self.info.energy_rate_watts = battery.energy_rate().get::<watt>();

        Ok(())
    }

    /// Read macOS-specific properties directly from `AppleSmartBattery` via IOKit
    /// in-process (zero `ioreg` subprocess spawns).
    fn refresh_iokit_extras(&mut self) {
        let Ok(service_name) = CString::new("AppleSmartBattery") else {
            return;
        };

        unsafe {
            let matching = IOServiceMatching(service_name.as_ptr());
            if matching.is_null() {
                return;
            }
            let service = IOServiceGetMatchingService(0, matching);
            if service == 0 {
                return;
            }

            let mut props: CFMutableDictionaryRef = null_mut();
            let kr = IORegistryEntryCreateCFProperties(service, &mut props, kCFAllocatorDefault, 0);
            IOObjectRelease(service);

            if kr != 0 || props.is_null() {
                return;
            }

            self.apply_iokit_properties(props as CFDictionaryRef);
            CFRelease(props as _);
        }
    }

    fn apply_iokit_properties(&mut self, props: CFDictionaryRef) {
        if let Some(val) =
            cfdict_get_i64(props, "InstantAmperage").or_else(|| cfdict_get_i64(props, "Amperage"))
        {
            self.info.amperage_ma = val as i32;
        }

        if self.info.voltage_mv == 0 {
            if let Some(val) = cfdict_get_i64(props, "Voltage")
                .or_else(|| cfdict_get_i64(props, "AppleRawBatteryVoltage"))
            {
                if val > 0 {
                    self.info.voltage_mv = val as u32;
                }
            }
        }

        if let Some(ext) = cfdict_get_bool(props, "ExternalConnected") {
            self.info.external_connected = ext;
        }

        let is_charging = cfdict_get_bool(props, "IsCharging").unwrap_or(false);

        if let Some(battery_data) = cfdict_get_dict(props, "BatteryData") {
            let max_mah = cfdict_get_i64(battery_data, "AppleRawMaxCapacity")
                .or_else(|| cfdict_get_i64(battery_data, "FullChargeCapacity"));
            let design_mah = cfdict_get_i64(battery_data, "DesignCapacity");
            let cur_mah = cfdict_get_i64(battery_data, "AppleRawCurrentCapacity")
                .or_else(|| cfdict_get_i64(battery_data, "RemainingCapacity"));

            apply_battery_capacities(max_mah, design_mah, cur_mah, &mut self.info);

            if let Some(min_soc) = cfdict_get_f64(battery_data, "DailyMinSoc") {
                self.info.daily_min_soc = Some(min_soc as f32);
            }
            if let Some(max_soc) = cfdict_get_f64(battery_data, "DailyMaxSoc") {
                self.info.daily_max_soc = Some(max_soc as f32);
            }
        }

        if self.info.external_connected {
            self.info.charger_watts = extract_charger_watts_iokit(props);

            if is_charging {
                self.info.state = ChargeState::Charging;
            } else if self.info.charge_percent >= 99.0 {
                self.info.state = ChargeState::Full;
            } else {
                self.info.state = ChargeState::NotCharging;
            }
        } else {
            self.info.state = ChargeState::Discharging;
            self.info.charger_watts = None;
        }
    }

    fn refresh_temperature_fallback(&mut self) {
        // macOS 27 removed the top-level `Temperature` key from `AppleSmartBattery`.
        // Fall back to AppleSMC battery temperature sensors (TB0T/TB1T/TB2T).
        if self.info.temperature_c.is_none() {
            if let Some(ref mut smc) = self.smc {
                self.info.temperature_c = smc.read_battery_temperature();
            }
        }
    }
}

fn cfstr(val: &str) -> CFStringRef {
    unsafe {
        CFStringCreateWithBytesNoCopy(
            kCFAllocatorDefault,
            val.as_ptr(),
            val.len() as isize,
            kCFStringEncodingUTF8,
            0,
            kCFAllocatorNull,
        )
    }
}

fn cfdict_get_val(dict: CFDictionaryRef, key: &str) -> Option<CFTypeRef> {
    unsafe {
        let key = cfstr(key);
        let val = CFDictionaryGetValue(dict, key as _);
        CFRelease(key as _);
        if val.is_null() {
            None
        } else {
            Some(val)
        }
    }
}

fn cfdict_get_dict(dict: CFDictionaryRef, key: &str) -> Option<CFDictionaryRef> {
    let val = cfdict_get_val(dict, key)?;
    unsafe { (CFGetTypeID(val) == CFDictionaryGetTypeID()).then_some(val as CFDictionaryRef) }
}

fn cfdict_get_bool(dict: CFDictionaryRef, key: &str) -> Option<bool> {
    let val = cfdict_get_val(dict, key)?;
    unsafe { (CFGetTypeID(val) == CFBooleanGetTypeID()).then_some(val == (kCFBooleanTrue as _)) }
}

fn cfdict_get_i64(dict: CFDictionaryRef, key: &str) -> Option<i64> {
    let val = cfdict_get_val(dict, key)?;
    unsafe {
        if CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i64 = 0;
        let ok = CFNumberGetValue(
            val as CFNumberRef,
            kCFNumberSInt64Type,
            &mut out as *mut i64 as *mut c_void,
        );
        ok.then_some(out)
    }
}

fn cfdict_get_f64(dict: CFDictionaryRef, key: &str) -> Option<f64> {
    let val = cfdict_get_val(dict, key)?;
    unsafe {
        if CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: f64 = 0.0;
        let ok = CFNumberGetValue(
            val as CFNumberRef,
            kCFNumberFloat64Type,
            &mut out as *mut f64 as *mut c_void,
        );
        ok.then_some(out)
    }
}

fn extract_charger_watts_iokit(props: CFDictionaryRef) -> Option<u32> {
    if let Some(adapter) = cfdict_get_dict(props, "AdapterDetails") {
        if let Some(w) = cfdict_get_i64(adapter, "Watts").filter(|&v| v > 0) {
            return u32::try_from(w).ok();
        }
    }

    if let Some(arr_val) = cfdict_get_val(props, "AppleRawAdapterDetails") {
        unsafe {
            if CFGetTypeID(arr_val) == CFArrayGetTypeID() {
                let arr = arr_val as CFArrayRef;
                let count = CFArrayGetCount(arr);
                for i in 0..count {
                    let elem = CFArrayGetValueAtIndex(arr, i);
                    if !elem.is_null() && CFGetTypeID(elem) == CFDictionaryGetTypeID() {
                        if let Some(w) =
                            cfdict_get_i64(elem as CFDictionaryRef, "Watts").filter(|&v| v > 0)
                        {
                            return u32::try_from(w).ok();
                        }
                    }
                }
            }
        }
    }

    None
}

/// Apply raw mAh capacity values (from macOS 27's nested `BatteryData` dictionary)
/// onto `BatteryInfo`.
///
/// macOS 27 moved `AppleRawMaxCapacity`, `AppleRawCurrentCapacity`, and
/// `DesignCapacity` from top-level `AppleSmartBattery` properties into
/// `BatteryData`. `starship-battery` still reads top-level keys, so it falls
/// back to the percentage-based `MaxCapacity` (100) and reports ~1 Wh.
fn apply_battery_capacities(
    max_mah: Option<i64>,
    design_mah: Option<i64>,
    cur_mah: Option<i64>,
    info: &mut BatteryInfo,
) {
    let Some(max_mah) = max_mah.filter(|&v| v > 0) else {
        return;
    };

    if info.voltage_mv == 0 {
        return;
    }

    let voltage_v = info.voltage_mv as f32 / 1000.0;
    info.max_capacity_wh = max_mah as f32 * voltage_v / 1000.0;

    if let Some(design_mah) = design_mah.filter(|&v| v > 0) {
        info.design_capacity_wh = design_mah as f32 * voltage_v / 1000.0;
        info.health_percent = ((max_mah as f32 / design_mah as f32) * 100.0).clamp(0.0, 100.0);
    }

    if let Some(cur_mah) = cur_mah.filter(|&v| v >= 0) {
        info.energy_wh = (cur_mah as f32 * voltage_v / 1000.0).min(info.max_capacity_wh);
    } else if info.charge_percent > 0.0 {
        info.energy_wh = info.max_capacity_wh * (info.charge_percent / 100.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_info() -> BatteryInfo {
        BatteryInfo {
            charge_percent: 90.0,
            voltage_mv: 12_724,
            max_capacity_wh: 1.2724,
            design_capacity_wh: 1.2724,
            health_percent: 100.0,
            energy_wh: 1.145,
            ..BatteryInfo::default()
        }
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.05,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn applies_nested_battery_data_capacities_macos_27() {
        let mut info = test_info();

        apply_battery_capacities(Some(6313), Some(6249), Some(5528), &mut info);

        assert_close(info.max_capacity_wh, 80.33);
        assert_close(info.design_capacity_wh, 79.51);
        assert_close(info.energy_wh, 70.34);
        assert_close(info.health_percent, 100.0);
    }

    #[test]
    fn computes_health_when_below_design_capacity() {
        let mut info = BatteryInfo {
            charge_percent: 88.0,
            voltage_mv: 12_550,
            ..BatteryInfo::default()
        };

        apply_battery_capacities(Some(4475), Some(4629), Some(3780), &mut info);

        assert_close(info.max_capacity_wh, 56.16);
        assert_close(info.design_capacity_wh, 58.09);
        assert_close(info.energy_wh, 47.44);
        assert_close(info.health_percent, 96.67);
    }

    #[test]
    fn leaves_capacities_unchanged_without_nested_keys() {
        let mut info = test_info();

        apply_battery_capacities(None, None, None, &mut info);

        assert_close(info.max_capacity_wh, 1.2724);
        assert_close(info.design_capacity_wh, 1.2724);
        assert_close(info.energy_wh, 1.145);
        assert_close(info.health_percent, 100.0);
    }

    #[test]
    fn falls_back_to_percent_energy_when_current_mah_missing() {
        let mut info = BatteryInfo {
            charge_percent: 88.0,
            voltage_mv: 12_550,
            ..BatteryInfo::default()
        };

        apply_battery_capacities(Some(4475), Some(4629), None, &mut info);

        assert_close(info.max_capacity_wh, 56.16);
        assert_close(info.design_capacity_wh, 58.09);
        assert_close(info.energy_wh, 49.42);
    }

    #[test]
    fn ignores_zero_capacity() {
        let mut info = test_info();

        apply_battery_capacities(Some(0), Some(4629), None, &mut info);

        assert_close(info.max_capacity_wh, 1.2724);
        assert_close(info.design_capacity_wh, 1.2724);
    }
}
