use std::collections::VecDeque;
use std::ffi::{c_void, CString};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use color_eyre::eyre::Result;
use core_foundation::array::CFArray;
use core_foundation::base::{TCFType, ToVoid};
use core_foundation::dictionary::{CFDictionary, CFMutableDictionary};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation_sys::array::{
    kCFTypeArrayCallBacks, CFArrayAppendValue, CFArrayCreateMutable, CFArrayGetCount,
    CFArrayGetValueAtIndex, CFArrayRef, CFMutableArrayRef,
};
use core_foundation_sys::base::{
    kCFAllocatorDefault, kCFAllocatorNull, CFAllocatorRef, CFGetTypeID, CFRelease, CFTypeRef,
};
use core_foundation_sys::dictionary::{
    CFDictionaryCreateMutableCopy, CFDictionaryGetCount, CFDictionaryGetTypeID,
    CFDictionaryGetValue, CFDictionaryRef, CFDictionarySetValue, CFMutableDictionaryRef,
};
use core_foundation_sys::number::{
    kCFNumberSInt64Type, CFNumberGetTypeID, CFNumberGetValue, CFNumberRef,
};
use core_foundation_sys::string::{
    kCFStringEncodingUTF8, CFStringCreateWithBytesNoCopy, CFStringGetCString, CFStringRef,
};

use crate::battery::BatteryProvider;
use crate::macos::battery::MacOSBattery;
use crate::macos::clpc;
use crate::macos::smc::{is_ram_power_key, Smc};
use crate::power::{PowerInfo, PowerProvider};
use crate::types::PowerMode;

const SMOOTHING_SAMPLE_COUNT: usize = 5;
const MIN_WARMUP_SAMPLES: usize = 3;

#[derive(Debug, Clone, Copy)]
struct PowerSample {
    cpu_power: f32,
    gpu_power: f32,
    system_power: f32,
}

type IOReportSubscriptionRef = *const c_void;

#[link(name = "IOReport", kind = "dylib")]
extern "C" {
    fn IOReportCopyAllChannels(a: u64, b: u64) -> CFDictionaryRef;

    fn IOReportCreateSubscription(
        a: *const c_void,
        b: CFMutableDictionaryRef,
        c: *mut CFMutableDictionaryRef,
        d: u64,
        e: *const c_void,
    ) -> IOReportSubscriptionRef;

    fn IOReportCreateSamples(
        a: IOReportSubscriptionRef,
        b: CFMutableDictionaryRef,
        c: *const c_void,
    ) -> CFDictionaryRef;

    fn IOReportCreateSamplesDelta(
        a: CFDictionaryRef,
        b: CFDictionaryRef,
        c: *const c_void,
    ) -> CFDictionaryRef;

    fn IOReportChannelGetGroup(a: CFDictionaryRef) -> CFStringRef;
    fn IOReportChannelGetSubGroup(a: CFDictionaryRef) -> CFStringRef;
    fn IOReportChannelGetChannelName(a: CFDictionaryRef) -> CFStringRef;
    fn IOReportChannelGetChannelID(a: CFDictionaryRef) -> u64;
    fn IOReportChannelGetDriverID(a: CFDictionaryRef) -> u64;
    fn IOReportChannelGetUnitLabel(a: CFDictionaryRef) -> CFStringRef;
    fn IOReportSimpleGetIntegerValue(a: CFDictionaryRef, b: i32) -> i64;
    fn IOReportStateGetCount(a: CFDictionaryRef) -> i32;
    fn IOReportStateGetNameForIndex(a: CFDictionaryRef, b: i32) -> CFStringRef;
    fn IOReportStateGetResidency(a: CFDictionaryRef, b: i32) -> i64;
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const i8) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingServices(
        mainPort: u32,
        matching: CFDictionaryRef,
        existing: *mut u32,
    ) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(obj: u32) -> u32;
    fn IORegistryEntryGetRegistryEntryID(entry: u32, entryID: *mut u64) -> i32;
    fn IORegistryEntryCreateCFProperties(
        entry: u32,
        properties: *mut CFMutableDictionaryRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> i32;
    fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
    fn IOPSGetProvidingPowerSourceType(snapshot: CFTypeRef) -> CFStringRef;
    fn IOPMCopyActivePMPreferences() -> CFDictionaryRef;
}

fn sysctl_str(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    unsafe {
        let mut size: usize = 0;
        if libc::sysctlbyname(cname.as_ptr(), null_mut(), &mut size, null_mut(), 0) != 0
            || size == 0
        {
            return None;
        }
        let mut buf = vec![0u8; size];
        if libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut size,
            null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(size.saturating_sub(1));
        String::from_utf8(buf).ok()
    }
}

fn macos_major_version(os_version: &str) -> Option<u32> {
    os_version.split('.').next()?.parse().ok()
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

fn from_cfstr(val: CFStringRef) -> String {
    if val.is_null() {
        return String::new();
    }
    unsafe {
        let mut buf = [0i8; 256];
        if CFStringGetCString(val, buf.as_mut_ptr(), buf.len() as isize, kCFStringEncodingUTF8) == 0
        {
            return String::new();
        }
        std::ffi::CStr::from_ptr(buf.as_ptr())
            .to_string_lossy()
            .to_string()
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

fn get_residencies(item: CFDictionaryRef) -> Vec<(String, i64)> {
    let count = unsafe { IOReportStateGetCount(item) };
    if count <= 0 {
        return Vec::new();
    }

    let mut res = Vec::with_capacity(count as usize);
    for i in 0..count {
        let name = from_cfstr(unsafe { IOReportStateGetNameForIndex(item, i) });
        let val = unsafe { IOReportStateGetResidency(item, i) };
        res.push((name, val));
    }
    res
}

fn is_clpc_energy_channel(group: &str, subgroup: &str, channel: &str, unit: &str) -> bool {
    group == "CLPC"
        && subgroup == "Energy Counters"
        && matches!(
            channel,
            "CPU Energy" | "GPU Energy" | "ANE" | "DRAM" | "DCS" | "Package Energy" | "AVE" | "ISP"
        )
        && matches!(unit, "nJ" | "mJ")
}

/// PMP `Energy` histograms of CPU clusters (`EACC0`, `PACC0`, `MACC1`, `PACC0 SRAM`),
/// including per-die groups (`PMP0`, `PMP1`, ...).
fn is_pmp_cpu_channel(group: &str, subgroup: &str, channel: &str) -> bool {
    let die = group
        .strip_prefix("PMP")
        .is_some_and(|x| x.bytes().all(|b| b.is_ascii_digit()));
    let name = channel.strip_suffix(" SRAM").unwrap_or(channel).as_bytes();
    let cluster = name.len() >= 4
        && name[0].is_ascii_uppercase()
        && &name[1..4] == b"ACC"
        && name[4..].iter().all(u8::is_ascii_digit);
    die && subgroup == "Energy" && cluster
}

fn is_pmp_ane_channel(group: &str, subgroup: &str, channel: &str, unit: &str) -> bool {
    group == "PMP"
        && subgroup == "Energy Counters"
        && channel.starts_with("ANE")
        && matches!(unit, "mJ" | "uJ" | "nJ")
}

fn is_pmp_mem_channel(group: &str, subgroup: &str, channel: &str, unit: &str) -> bool {
    group == "PMP"
        && subgroup == "Energy Counters"
        && (channel.starts_with("DRAM") || channel.starts_with("DCS"))
        && matches!(unit, "mJ" | "uJ" | "nJ")
}

fn is_energy_model_channel(group: &str, channel: &str) -> bool {
    if group != "Energy Model" {
        return false;
    }
    channel == "GPU Energy"
        || channel == "GPU"
        || channel.ends_with("CPU Energy")
        || channel.starts_with("ANE")
        || channel.starts_with("DRAM")
        || channel.starts_with("DCS")
        || channel.starts_with("GPU SRAM")
}

fn channel_filter(
    group: &str,
    subgroup: &str,
    channel: &str,
    unit: &str,
    include_pmp_cpu: bool,
) -> bool {
    is_clpc_energy_channel(group, subgroup, channel, unit)
        || is_energy_model_channel(group, channel)
        || is_pmp_ane_channel(group, subgroup, channel, unit)
        || is_pmp_mem_channel(group, subgroup, channel, unit)
        || (include_pmp_cpu && is_pmp_cpu_channel(group, subgroup, channel))
}

fn make_clpc_energy_channel(
    driver: u64,
    id: u64,
    name: &str,
    unit: &str,
) -> CFMutableDictionary<CFString, core_foundation::base::CFType> {
    // IOReportTypes.h: simple integer (1), power category (2), 1 element; energy in nJ or mJ.
    let channel_type = 1i64 | (2 << 16) | (1 << 32);
    let unit_code = (3i64 << 56) | ((if unit == "mJ" { 124i64 } else { 118 }) << 32);

    let legend = CFArray::from_CFTypes(&[
        CFNumber::from(id as i64).into_CFType(),
        CFNumber::from(channel_type).into_CFType(),
        CFString::new(name).into_CFType(),
    ]);
    let info = CFDictionary::from_CFType_pairs(&[(
        CFString::new("IOReportChannelUnit"),
        CFNumber::from(unit_code),
    )]);
    let channel = CFDictionary::from_CFType_pairs(&[
        (
            CFString::new("DriverID"),
            CFNumber::from(driver as i64).into_CFType(),
        ),
        (
            CFString::new("DriverName"),
            CFString::new("AppleCLPC").into_CFType(),
        ),
        (
            CFString::new("IOReportGroupName"),
            CFString::new("CLPC").into_CFType(),
        ),
        (
            CFString::new("IOReportSubGroupName"),
            CFString::new("Energy Counters").into_CFType(),
        ),
        (CFString::new("IOReportChannelInfo"), info.into_CFType()),
        (CFString::new("LegendChannel"), legend.into_CFType()),
    ]);

    CFMutableDictionary::from(&channel)
}

fn append_clpc_channels(selected: CFMutableArrayRef, os_version: &str) -> bool {
    let Ok(service_name) = CString::new("AppleCLPC") else {
        return false;
    };

    let mut added_cpu = false;

    unsafe {
        let matching = IOServiceMatching(service_name.as_ptr());
        if matching.is_null() {
            return false;
        }
        let mut iter = 0u32;
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return false;
        }

        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }

            let mut driver_id = 0u64;
            let got_id = IORegistryEntryGetRegistryEntryID(entry, &mut driver_id) == 0;
            let mut props: CFMutableDictionaryRef = null_mut();
            let got_props = got_id
                && IORegistryEntryCreateCFProperties(entry, &mut props, kCFAllocatorDefault, 0)
                    == 0
                && !props.is_null();

            IOObjectRelease(entry);

            if !got_props {
                continue;
            }

            let bundle = cfdict_get_val(props as CFDictionaryRef, "CFBundleIdentifier")
                .map(|v| from_cfstr(v as CFStringRef));
            CFRelease(props as _);

            let Some(bundle) = bundle else {
                continue;
            };
            let Some(channels) = clpc::energy_channels(&bundle, os_version) else {
                continue;
            };

            for (id, name, unit) in channels {
                let exists = (0..CFArrayGetCount(selected)).any(|i| {
                    let item = CFArrayGetValueAtIndex(selected, i) as CFDictionaryRef;
                    IOReportChannelGetDriverID(item) == driver_id
                        && IOReportChannelGetChannelID(item) as u32 == id as u32
                });

                if !exists {
                    let channel = make_clpc_energy_channel(driver_id, id, name, unit);
                    CFArrayAppendValue(selected, channel.to_void());
                    if name == "CPU Energy" {
                        added_cpu = true;
                    }
                }
            }
        }

        IOObjectRelease(iter);
    }

    added_cpu
}

struct IOReportIterator {
    sample: CFDictionaryRef,
    items: CFArrayRef,
    index: isize,
    count: isize,
}

impl IOReportIterator {
    fn new(sample: CFDictionaryRef) -> Option<Self> {
        let items = cfdict_get_val(sample, "IOReportChannels")? as CFArrayRef;
        let count = unsafe { CFArrayGetCount(items) };
        Some(Self {
            sample,
            items,
            index: 0,
            count,
        })
    }
}

impl Drop for IOReportIterator {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.sample as _);
        }
    }
}

struct ChannelData {
    group: String,
    subgroup: String,
    channel: String,
    unit: String,
    value: i64,
    item: CFDictionaryRef,
}

impl Iterator for IOReportIterator {
    type Item = ChannelData;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.count {
            return None;
        }

        let item = unsafe { CFArrayGetValueAtIndex(self.items, self.index) } as CFDictionaryRef;
        self.index += 1;

        if item.is_null() {
            return self.next();
        }

        let group = from_cfstr(unsafe { IOReportChannelGetGroup(item) });
        let subgroup = from_cfstr(unsafe { IOReportChannelGetSubGroup(item) });
        let channel = from_cfstr(unsafe { IOReportChannelGetChannelName(item) });
        let unit = from_cfstr(unsafe { IOReportChannelGetUnitLabel(item) })
            .trim()
            .to_string();
        let value = unsafe { IOReportSimpleGetIntegerValue(item, 0) };

        Some(ChannelData {
            group,
            subgroup,
            channel,
            unit,
            value,
            item,
        })
    }
}

struct IOReportSubscription {
    subscription: IOReportSubscriptionRef,
    channels: CFMutableDictionaryRef,
}

impl IOReportSubscription {
    fn new(os_version: &str, em_freezes: bool) -> Option<Self> {
        let sub = Self::build(os_version, false)?;
        // If on macOS 27+ and CLPC CPU Energy isn't available (e.g., future unknown chip
        // or macOS 28+), rebuild with PMP CPU power histograms enabled as backup.
        if em_freezes && !sub.has_channel("CLPC", "CPU Energy") {
            return Self::build(os_version, true).or(Some(sub));
        }
        Some(sub)
    }

    fn build(os_version: &str, include_pmp_cpu: bool) -> Option<Self> {
        unsafe {
            let all = IOReportCopyAllChannels(0, 0);
            if all.is_null() {
                return None;
            }

            let Some(all_items) = cfdict_get_val(all, "IOReportChannels") else {
                CFRelease(all as _);
                return None;
            };
            let all_items = all_items as CFArrayRef;

            let dict_count = CFDictionaryGetCount(all);
            let chan = CFDictionaryCreateMutableCopy(kCFAllocatorDefault, dict_count, all);
            if chan.is_null() {
                CFRelease(all as _);
                return None;
            }

            let selected = CFArrayCreateMutable(kCFAllocatorDefault, 0, &kCFTypeArrayCallBacks);
            if selected.is_null() {
                CFRelease(chan as _);
                CFRelease(all as _);
                return None;
            }

            let total = CFArrayGetCount(all_items);
            for i in 0..total {
                let item = CFArrayGetValueAtIndex(all_items, i) as CFDictionaryRef;
                if item.is_null() {
                    continue;
                }
                let group = from_cfstr(IOReportChannelGetGroup(item));
                let subgroup = from_cfstr(IOReportChannelGetSubGroup(item));
                let channel = from_cfstr(IOReportChannelGetChannelName(item));
                let unit = from_cfstr(IOReportChannelGetUnitLabel(item))
                    .trim()
                    .to_string();

                if channel_filter(&group, &subgroup, &channel, &unit, include_pmp_cpu) {
                    CFArrayAppendValue(selected, item as _);
                }
            }

            let _ = append_clpc_channels(selected, os_version);

            if CFArrayGetCount(selected) == 0 {
                CFRelease(selected as _);
                CFRelease(chan as _);
                CFRelease(all as _);
                return None;
            }

            let key = cfstr("IOReportChannels");
            CFDictionarySetValue(chan, key as _, selected as _);
            CFRelease(key as _);

            let mut sub_dict: CFMutableDictionaryRef = null_mut();
            let subscription = IOReportCreateSubscription(null(), chan, &mut sub_dict, 0, null());

            CFRelease(selected as _);
            CFRelease(chan as _);
            CFRelease(all as _);

            if subscription.is_null() || sub_dict.is_null() {
                if !subscription.is_null() {
                    CFRelease(subscription as _);
                }
                if !sub_dict.is_null() {
                    CFRelease(sub_dict as _);
                }
                return None;
            }

            Some(Self {
                subscription,
                channels: sub_dict,
            })
        }
    }

    fn has_channel(&self, group: &str, channel: &str) -> bool {
        let Some(items) = cfdict_get_val(self.channels as CFDictionaryRef, "IOReportChannels")
        else {
            return false;
        };
        let items = items as CFArrayRef;
        let count = unsafe { CFArrayGetCount(items) };
        for i in 0..count {
            let item = unsafe { CFArrayGetValueAtIndex(items, i) } as CFDictionaryRef;
            if item.is_null() {
                continue;
            }
            let g = from_cfstr(unsafe { IOReportChannelGetGroup(item) });
            let c = from_cfstr(unsafe { IOReportChannelGetChannelName(item) });
            if g == group && c == channel {
                return true;
            }
        }
        false
    }

    fn sample(&self) -> Option<CFDictionaryRef> {
        let sample = unsafe { IOReportCreateSamples(self.subscription, self.channels, null()) };
        if sample.is_null() {
            None
        } else {
            Some(sample)
        }
    }
}

impl Drop for IOReportSubscription {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.channels as _);
            CFRelease(self.subscription as _);
        }
    }
}

/// Multi-source power aggregator prioritizing reliable telemetry per macOS generation.
#[derive(Default)]
struct PowerSources {
    clpc: Option<f32>,
    energy_model: Option<f32>,
    pmp: Option<f32>,
    em_freezes: bool,
    sys: Option<f32>,
}

impl PowerSources {
    fn new(em_freezes: bool, sys: Option<f32>) -> Self {
        Self {
            em_freezes,
            sys,
            ..Default::default()
        }
    }

    fn add_clpc(&mut self, watts: f32) {
        if watts.is_finite() && watts >= 0.0 {
            *self.clpc.get_or_insert(0.0) += watts;
        }
    }

    fn add_energy_model(&mut self, watts: f32) {
        if watts.is_finite() && watts >= 0.0 {
            *self.energy_model.get_or_insert(0.0) += watts;
        }
    }

    fn add_pmp(&mut self, watts: f32) {
        if watts.is_finite() && watts >= 0.0 {
            *self.pmp.get_or_insert(0.0) += watts;
        }
    }

    fn best(&self, smc: impl FnOnce() -> Option<f32>) -> Option<f32> {
        if !self.em_freezes {
            return self.clpc.or(self.energy_model).or(self.pmp).or_else(smc);
        }

        // On macOS 27+, `Energy Model` counters can freeze at 0 and later catch up in
        // a massive single-sample spike. Prefer CLPC counters (including valid 0.0 idle),
        // then PMP histograms/counters, then spike-checked Energy Model, then SMC.
        self.clpc
            .or_else(|| first_valid([self.pmp, self.energy_model], smc, self.sys))
    }
}

fn is_spike(watts: f32, sys: Option<f32>) -> bool {
    sys.is_some_and(|sys| sys > 0.0 && watts > 10.0 * sys + 100.0)
}

fn first_valid(
    watts: [Option<f32>; 2],
    smc: impl FnOnce() -> Option<f32>,
    sys: Option<f32>,
) -> Option<f32> {
    let mut first = None;
    for w in watts.into_iter().chain(std::iter::once_with(smc)).flatten() {
        let checked = if is_spike(w, sys) { 0.0 } else { w };
        if checked > 0.0 {
            return Some(checked);
        }
        first = first.or(Some(checked));
    }
    first
}

fn checked_power(watts: f32, sys: Option<f32>) -> f32 {
    if sys.is_some_and(|sys| sys > 0.0 && watts > sys) {
        0.0
    } else {
        watts
    }
}

/// Compute average watts from a PMP power histogram (`"0.250W"`, `"1W"`, ...),
/// treating the lowest idle bin as 0 W.
fn histogram_watts(residencies: &[(String, i64)]) -> Option<f32> {
    if residencies.len() < 2 {
        return None;
    }

    let mut total = 0.0f64;
    let mut watts = 0.0f64;
    for (i, (name, residency)) in residencies.iter().enumerate() {
        let bin: f64 = name.trim().strip_suffix('W')?.parse().ok()?;
        if !bin.is_finite() || bin < 0.0 || *residency < 0 {
            return None;
        }
        total += *residency as f64;
        if i > 0 {
            watts += bin * *residency as f64;
        }
    }

    Some(if total == 0.0 {
        0.0
    } else {
        (watts / total) as f32
    })
}

fn pmp_cpu_watts(channels: &[(bool, Option<f32>)]) -> Option<f32> {
    let use_bare = channels.iter().any(|&(in_pmp, _)| in_pmp);
    let mut iter = channels
        .iter()
        .filter(|&&(in_pmp, _)| in_pmp == use_bare)
        .map(|&(_, watts)| watts)
        .peekable();
    iter.peek()?;
    let mut sum = 0.0f32;
    for w in iter {
        let val = w.filter(|x| x.is_finite() && *x >= 0.0)?;
        sum += val;
    }
    Some(sum)
}

pub struct MacOSPower {
    info: PowerInfo,
    subscription: Option<IOReportSubscription>,
    smc: Option<Smc>,
    smc_ram_keys: Vec<String>,
    has_battery: bool,
    em_freezes: bool,
    last_sample: Option<CFDictionaryRef>,
    last_sample_time: Option<Instant>,
    cpu_power: f32,
    gpu_power: f32,
    ane_power: f32,
    package_power: f32,
    system_power: f32,
    samples: VecDeque<PowerSample>,
}

impl PowerProvider for MacOSPower {
    fn new() -> Result<Self> {
        let os_version = sysctl_str("kern.osproductversion").unwrap_or_default();
        let em_freezes = macos_major_version(&os_version).is_some_and(|v| v >= 27);
        let subscription = IOReportSubscription::new(&os_version, em_freezes);
        let mut smc = Smc::new();
        let smc_ram_keys = smc
            .as_mut()
            .map(|s| {
                let mut keys: Vec<String> = s
                    .read_all_key_names()
                    .into_iter()
                    .filter(|k| is_ram_power_key(k))
                    .collect();
                keys.sort();
                keys.dedup();
                keys
            })
            .unwrap_or_default();
        let has_battery = MacOSBattery::is_available();

        let mut provider = Self {
            info: PowerInfo::default(),
            subscription,
            smc,
            smc_ram_keys,
            has_battery,
            em_freezes,
            last_sample: None,
            last_sample_time: None,
            cpu_power: 0.0,
            gpu_power: 0.0,
            ane_power: 0.0,
            package_power: 0.0,
            system_power: 0.0,
            samples: VecDeque::with_capacity(SMOOTHING_SAMPLE_COUNT),
        };

        let sys_watts = provider.read_smc_system_power();

        if let Some(ref sub) = provider.subscription {
            if let Some(sample1) = sub.sample() {
                let t0 = Instant::now();
                std::thread::sleep(Duration::from_millis(100));
                if let Some(sample2) = sub.sample() {
                    let elapsed = t0.elapsed();
                    provider.calculate_power_from_delta(sample1, sample2, elapsed, sys_watts);
                    unsafe { CFRelease(sample1 as _) };
                    provider.last_sample = Some(sample2);
                    provider.last_sample_time = Some(Instant::now());
                } else {
                    unsafe { CFRelease(sample1 as _) };
                }
            }
        }

        provider.apply_system_power(sys_watts);
        provider.refresh_power_mode();
        provider.record_sample();
        provider.update_info();
        Ok(provider)
    }

    fn refresh(&mut self) -> Result<()> {
        let sys_watts = self.read_smc_system_power();
        self.refresh_power_metrics(sys_watts);
        self.apply_system_power(sys_watts);
        self.refresh_power_mode();
        self.record_sample();
        self.update_info();
        Ok(())
    }

    fn info(&self) -> &PowerInfo {
        &self.info
    }
}

impl MacOSPower {
    fn update_info(&mut self) {
        self.info.cpu_power_watts = self.smoothed_value(|s| s.cpu_power);
        self.info.gpu_power_watts = self.smoothed_value(|s| s.gpu_power);
        self.info.system_power_watts = self.smoothed_value(|s| s.system_power);
        self.info.is_warmed_up = self.samples.len() >= MIN_WARMUP_SAMPLES;
    }

    fn record_sample(&mut self) {
        let sample = PowerSample {
            cpu_power: self.cpu_power,
            gpu_power: self.gpu_power,
            system_power: self.system_power,
        };

        if self.samples.len() >= SMOOTHING_SAMPLE_COUNT {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    fn smoothed_value<F>(&self, extractor: F) -> f32
    where
        F: Fn(&PowerSample) -> f32,
    {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: f32 = self.samples.iter().map(extractor).sum();
        sum / self.samples.len() as f32
    }

    fn read_smc_system_power(&mut self) -> Option<f32> {
        self.smc
            .as_mut()
            .and_then(|s| s.read_system_power(self.has_battery))
    }

    fn apply_system_power(&mut self, sys_watts: Option<f32>) {
        if let Some(power) = sys_watts {
            self.system_power = power.max(self.package_power);
        } else {
            self.system_power = self.package_power;
        }
    }

    fn refresh_power_metrics(&mut self, sys_watts: Option<f32>) {
        let Some(ref subscription) = self.subscription else {
            self.fallback_power_estimate();
            return;
        };

        let Some(current_sample) = subscription.sample() else {
            self.fallback_power_estimate();
            return;
        };

        let (Some(prev_sample), Some(prev_time)) = (self.last_sample, self.last_sample_time) else {
            self.last_sample = Some(current_sample);
            self.last_sample_time = Some(Instant::now());
            return;
        };

        let elapsed = prev_time.elapsed();
        self.calculate_power_from_delta(prev_sample, current_sample, elapsed, sys_watts);

        unsafe {
            CFRelease(prev_sample as _);
        }

        self.last_sample = Some(current_sample);
        self.last_sample_time = Some(Instant::now());
    }

    fn calculate_power_from_delta(
        &mut self,
        prev: CFDictionaryRef,
        current: CFDictionaryRef,
        elapsed: Duration,
        sys_watts: Option<f32>,
    ) {
        let delta = unsafe { IOReportCreateSamplesDelta(prev, current, null()) };
        if delta.is_null() {
            self.fallback_power_estimate();
            return;
        }

        let elapsed_secs = elapsed.as_secs_f64();
        if elapsed_secs < 1e-6 {
            unsafe { CFRelease(delta as _) };
            return;
        }

        let mut cpu_src = PowerSources::new(self.em_freezes, sys_watts);
        let mut gpu_src = PowerSources::new(self.em_freezes, sys_watts);
        let mut ane_src = PowerSources::new(self.em_freezes, sys_watts);
        let mut ram_src = PowerSources::new(self.em_freezes, sys_watts);
        let mut dcs_src = PowerSources::new(self.em_freezes, sys_watts);
        let mut chip_src = PowerSources::default();
        let mut media_src = PowerSources::default();
        let mut gpu_sram_em = 0.0f32;
        let mut legacy_gpu_em: Option<f32> = None;
        let mut pmp_cpu = Vec::new();

        if let Some(iter) = IOReportIterator::new(delta) {
            for ch in iter {
                if is_clpc_energy_channel(&ch.group, &ch.subgroup, &ch.channel, &ch.unit) {
                    if let Some(w) = energy_to_watts(ch.value, &ch.unit, elapsed_secs) {
                        match ch.channel.as_str() {
                            "CPU Energy" => cpu_src.add_clpc(w),
                            "GPU Energy" => gpu_src.add_clpc(w),
                            "ANE" => ane_src.add_clpc(w),
                            "DRAM" => ram_src.add_clpc(w),
                            "DCS" => dcs_src.add_clpc(w),
                            "Package Energy" => chip_src.add_clpc(w),
                            "AVE" | "ISP" => media_src.add_clpc(w),
                            _ => {}
                        }
                    }
                    continue;
                }

                if ch.group == "Energy Model" {
                    let Some(w) = energy_to_watts(ch.value, &ch.unit, elapsed_secs) else {
                        continue;
                    };

                    match ch.channel.as_str() {
                        "GPU Energy" => gpu_src.add_energy_model(w),
                        "GPU" => *legacy_gpu_em.get_or_insert(0.0) += w,
                        c if c.ends_with("CPU Energy") => cpu_src.add_energy_model(w),
                        c if c.starts_with("ANE") => ane_src.add_energy_model(w),
                        c if c.starts_with("DRAM") => ram_src.add_energy_model(w),
                        c if c.starts_with("DCS") => dcs_src.add_energy_model(w),
                        c if c.starts_with("GPU SRAM") && w >= 0.0 => gpu_sram_em += w,
                        _ => {}
                    }
                    continue;
                }

                if is_pmp_cpu_channel(&ch.group, &ch.subgroup, &ch.channel) {
                    let watts = histogram_watts(&get_residencies(ch.item));
                    pmp_cpu.push((ch.group == "PMP", watts));
                    continue;
                }

                if is_pmp_ane_channel(&ch.group, &ch.subgroup, &ch.channel, &ch.unit) {
                    if let Some(w) = energy_to_watts(ch.value, &ch.unit, elapsed_secs) {
                        ane_src.add_pmp(w);
                    }
                    continue;
                }

                if is_pmp_mem_channel(&ch.group, &ch.subgroup, &ch.channel, &ch.unit) {
                    if let Some(w) = energy_to_watts(ch.value, &ch.unit, elapsed_secs) {
                        if ch.channel.starts_with("DCS") {
                            dcs_src.add_pmp(w);
                        } else {
                            ram_src.add_pmp(w);
                        }
                    }
                }
            }
        }

        // Only fall back to legacy "GPU" Energy Model channel if "GPU Energy" was absent.
        if gpu_src.energy_model.is_none() {
            if let Some(w) = legacy_gpu_em {
                gpu_src.add_energy_model(w);
            }
        }

        cpu_src.pmp = pmp_cpu_watts(&pmp_cpu);

        let cpu_power = cpu_src.best(|| None).unwrap_or(0.0);
        let gpu_power = gpu_src.best(|| None).unwrap_or(0.0);
        let ane_power = ane_src.best(|| None).unwrap_or(0.0);
        let smc_ram = || {
            self.smc
                .as_mut()
                .and_then(|s| s.read_dram_power(&self.smc_ram_keys))
        };
        let ram_power = checked_power(ram_src.best(smc_ram).unwrap_or(0.0), sys_watts);
        let dcs_power = dcs_src
            .best(|| None)
            .map(|w| checked_power(w, sys_watts))
            .unwrap_or(0.0);
        let media_power = media_src.clpc.unwrap_or(0.0);
        let gpu_sram = if gpu_src.clpc.is_some() {
            0.0
        } else {
            checked_power(gpu_sram_em, sys_watts)
        };

        let parts_sum =
            cpu_power + gpu_power + ane_power + ram_power + dcs_power + media_power + gpu_sram;
        let clpc_package = checked_power(chip_src.clpc.unwrap_or(0.0), sys_watts);

        self.cpu_power = cpu_power;
        self.gpu_power = gpu_power;
        self.ane_power = ane_power;
        self.package_power = clpc_package.max(parts_sum);
    }

    fn fallback_power_estimate(&mut self) {
        use sysinfo::System;

        let mut sys = System::new_all();
        sys.refresh_all();
        std::thread::sleep(Duration::from_millis(50));
        sys.refresh_all();

        let cpu_count = sys.cpus().len().max(1) as f32;
        let cpu_usage: f32 =
            sys.cpus().iter().map(|cpu| cpu.cpu_usage()).sum::<f32>() / cpu_count;

        let base_power = 2.0;
        let max_cpu_power = 15.0;
        self.cpu_power = base_power + (cpu_usage / 100.0) * max_cpu_power;
        self.gpu_power = 1.0;
        self.ane_power = 0.0;
        self.package_power = self.cpu_power + self.gpu_power;
    }

    fn refresh_power_mode(&mut self) {
        if let Some(mode) = read_power_mode_native() {
            self.info.power_mode = mode;
            return;
        }

        if let Ok(output) = Command::new("pmset").args(["-g"]).output() {
            let stdout = String::from_utf8_lossy(&output.stdout);

            let check_mode = |key: &str| {
                stdout.lines().any(|line| {
                    let mut parts = line.split_whitespace();
                    matches!(
                        (parts.next(), parts.next()),
                        (Some(k), Some("1")) if k == key
                    )
                })
            };

            if check_mode("lowpowermode") {
                self.info.power_mode = PowerMode::LowPower;
            } else if check_mode("highpowermode") {
                self.info.power_mode = PowerMode::HighPerformance;
            } else {
                self.info.power_mode = PowerMode::Automatic;
            }
        }
    }
}

/// Read macOS power mode directly via IOKit without spawning `pmset`.
fn read_power_mode_native() -> Option<PowerMode> {
    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return None;
        }
        let source_type = IOPSGetProvidingPowerSourceType(blob);
        if source_type.is_null() {
            CFRelease(blob);
            return None;
        }

        let prefs = IOPMCopyActivePMPreferences();
        if prefs.is_null() {
            CFRelease(blob);
            return None;
        }

        let active_val = CFDictionaryGetValue(prefs, source_type as _);
        let result = if !active_val.is_null() && CFGetTypeID(active_val) == CFDictionaryGetTypeID()
        {
            let active = active_val as CFDictionaryRef;
            let low = cfdict_get_i64(active, "LowPowerMode").unwrap_or(0);
            let high = cfdict_get_i64(active, "HighPowerMode").unwrap_or(0);
            let power_mode = cfdict_get_i64(active, "PowerMode").unwrap_or(0);

            if low == 1 || power_mode == 1 {
                Some(PowerMode::LowPower)
            } else if high == 1 || power_mode == 2 {
                Some(PowerMode::HighPerformance)
            } else {
                Some(PowerMode::Automatic)
            }
        } else {
            None
        };

        CFRelease(prefs as _);
        CFRelease(blob);
        result
    }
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

impl Drop for MacOSPower {
    fn drop(&mut self) {
        if let Some(sample) = self.last_sample {
            unsafe {
                CFRelease(sample as _);
            }
        }
    }
}

fn energy_to_watts(value: i64, unit: &str, duration_secs: f64) -> Option<f32> {
    if duration_secs <= 0.0 || value < 0 {
        return None;
    }
    let val = value as f64;
    let watts = match unit {
        "mJ" => val / 1_000.0 / duration_secs,
        "uJ" => val / 1_000_000.0 / duration_secs,
        "nJ" => val / 1_000_000_000.0 / duration_secs,
        _ => return None,
    };

    (watts.is_finite() && watts >= 0.0).then_some(watts as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_energy_units_accurately() {
        assert!((energy_to_watts(500_000_000, "nJ", 0.5).unwrap() - 1.0).abs() < 1e-4);
        assert!((energy_to_watts(1_000_000, "uJ", 0.25).unwrap() - 4.0).abs() < 1e-4);
        assert!((energy_to_watts(250, "mJ", 0.5).unwrap() - 0.5).abs() < 1e-4);
        assert!(energy_to_watts(-10, "nJ", 1.0).is_none());
        assert!(energy_to_watts(100, "events", 1.0).is_none());
    }

    #[test]
    fn prefers_clpc_on_macos_27_including_idle_zero() {
        let mut src = PowerSources::new(true, Some(10.0));
        src.add_clpc(0.0);
        src.add_energy_model(5.0);
        src.add_pmp(3.0);
        assert_eq!(src.best(|| Some(1.0)), Some(0.0));
    }

    #[test]
    fn filters_frozen_energy_model_catchup_spikes_on_macos_27() {
        let mut src = PowerSources::new(true, Some(10.0));
        src.add_energy_model(600.0);
        assert_eq!(src.best(|| Some(1.2)), Some(1.2));

        let mut src_with_pmp = PowerSources::new(true, Some(10.0));
        src_with_pmp.add_energy_model(0.0);
        src_with_pmp.add_pmp(2.4);
        assert_eq!(src_with_pmp.best(|| None), Some(2.4));
    }

    #[test]
    fn computes_pmp_histogram_watts() {
        let bins: Vec<(String, i64)> = [("   1W", 2), ("4W", 1), ("6W", 1)]
            .into_iter()
            .map(|(n, r)| (n.to_string(), r))
            .collect();
        assert_eq!(histogram_watts(&bins), Some(2.5));
        assert_eq!(histogram_watts(&[("1W".to_string(), 1)]), None);
    }

    #[test]
    fn matches_pmp_cpu_channels() {
        assert!(is_pmp_cpu_channel("PMP", "Energy", "EACC0"));
        assert!(is_pmp_cpu_channel("PMP", "Energy", "PACC0 SRAM"));
        assert!(is_pmp_cpu_channel("PMP1", "Energy", "MACC1"));
        assert!(!is_pmp_cpu_channel("PMP", "Energy", "AGX"));
        assert!(!is_pmp_cpu_channel("PMP", "Energy Counters", "PACC0"));
    }

    #[test]
    fn parses_macos_major_version() {
        assert_eq!(macos_major_version("27.2.1"), Some(27));
        assert_eq!(macos_major_version("15.4"), Some(15));
        assert_eq!(macos_major_version(""), None);
    }
}
