use std::time::Duration;

use color_eyre::eyre::Result;
use sysinfo::System as SysinfoSystem;
use systemstat::{Platform, System as SystemstatSystem};

const BYTES_PER_GIB: f64 = 1_073_741_824.0;

pub struct SystemStatsData {
    systemstat: SystemstatSystem,
    sysinfo: SysinfoSystem,
    cpu_usage_percent: f32,
    load_one: f32,
    load_five: f32,
    load_fifteen: f32,
    memory_used_bytes: u64,
    memory_total_bytes: u64,
    memory_pressure_level: Option<u8>,
    memory_pressure_percent: Option<u8>,
    uptime: Duration,
    warmed_up: bool,
}

impl SystemStatsData {
    pub fn new() -> Result<Self> {
        let systemstat = SystemstatSystem::new();
        let sysinfo = SysinfoSystem::new();

        let mut stats = Self {
            systemstat,
            sysinfo,
            cpu_usage_percent: 0.0,
            load_one: 0.0,
            load_five: 0.0,
            load_fifteen: 0.0,
            memory_used_bytes: 0,
            memory_total_bytes: 0,
            memory_pressure_level: None,
            memory_pressure_percent: None,
            uptime: Duration::ZERO,
            warmed_up: false,
        };

        stats.refresh_load_average();
        stats.refresh_memory();
        stats.refresh_uptime();

        Ok(stats)
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.refresh_cpu();
        self.refresh_load_average();
        self.refresh_memory();
        self.refresh_uptime();
        self.warmed_up = true;
        Ok(())
    }

    fn refresh_cpu(&mut self) {
        self.sysinfo.refresh_cpu_usage();
        let cpus = self.sysinfo.cpus();
        if !cpus.is_empty() {
            let total: f32 = cpus.iter().map(|cpu| cpu.cpu_usage()).sum();
            self.cpu_usage_percent = total / cpus.len() as f32;
        }
    }

    fn refresh_load_average(&mut self) {
        if let Ok(load) = self.systemstat.load_average() {
            self.load_one = load.one;
            self.load_five = load.five;
            self.load_fifteen = load.fifteen;
        }
    }

    fn refresh_memory(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Some((used, total)) = macos_activity_monitor_memory() {
                self.memory_used_bytes = used;
                self.memory_total_bytes = total;
                self.memory_pressure_level =
                    sysctl_u32("kern.memorystatus_vm_pressure_level").and_then(map_pressure_level);
                self.memory_pressure_percent =
                    sysctl_u32("kern.memorystatus_level").and_then(map_pressure_percent);
                return;
            }
        }

        if let Ok(mem) = self.systemstat.memory() {
            self.memory_total_bytes = mem.total.as_u64();
            let free = mem.free.as_u64();
            self.memory_used_bytes = self.memory_total_bytes.saturating_sub(free);
        }
    }

    fn refresh_uptime(&mut self) {
        if let Ok(uptime) = self.systemstat.uptime() {
            self.uptime = uptime;
        }
    }

    pub fn cpu_usage_percent(&self) -> f32 {
        self.cpu_usage_percent
    }

    pub fn load_one(&self) -> f32 {
        self.load_one
    }

    pub fn load_five(&self) -> f32 {
        self.load_five
    }

    pub fn load_fifteen(&self) -> f32 {
        self.load_fifteen
    }

    pub fn load_formatted(&self) -> String {
        format!(
            "{:.2} {:.2} {:.2}",
            self.load_one, self.load_five, self.load_fifteen
        )
    }

    pub fn memory_used_bytes(&self) -> u64 {
        self.memory_used_bytes
    }

    pub fn memory_total_bytes(&self) -> u64 {
        self.memory_total_bytes
    }

    pub fn memory_used_gb(&self) -> f64 {
        self.memory_used_bytes as f64 / BYTES_PER_GIB
    }

    pub fn memory_total_gb(&self) -> f64 {
        self.memory_total_bytes as f64 / BYTES_PER_GIB
    }

    /// macOS Activity Monitor kernel memory pressure level:
    /// `0` = Normal (green), `1` = Warning (yellow), `2` = Critical (red).
    pub fn memory_pressure_level(&self) -> Option<u8> {
        self.memory_pressure_level
    }

    /// macOS Activity Monitor memory pressure percentage (`0..=100`).
    pub fn memory_pressure_percent(&self) -> Option<u8> {
        self.memory_pressure_percent
    }

    pub fn memory_pressure_label(&self) -> Option<&'static str> {
        match self.memory_pressure_level? {
            0 => Some("Normal"),
            1 => Some("Warning"),
            _ => Some("Critical"),
        }
    }

    pub fn memory_formatted(&self) -> String {
        format!(
            "{:.1}/{:.0} GiB",
            self.memory_used_gb(),
            self.memory_total_gb()
        )
    }

    pub fn uptime_formatted(&self) -> String {
        let total_secs = self.uptime.as_secs();
        let days = total_secs / 86400;
        let hours = (total_secs % 86400) / 3600;
        let minutes = (total_secs % 3600) / 60;

        if days > 0 {
            format!("{}d {}h", days, hours)
        } else if hours > 0 {
            format!("{}h {}m", hours, minutes)
        } else {
            format!("{}m", minutes)
        }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.uptime.as_secs()
    }

    pub fn is_warmed_up(&self) -> bool {
        self.warmed_up
    }

    pub fn update_from_snapshot(&mut self, snapshot: &crate::daemon::SystemStatsSnapshot) {
        self.cpu_usage_percent = snapshot.cpu_usage_percent;
        self.load_one = snapshot.load_one;
        self.load_five = snapshot.load_five;
        self.load_fifteen = snapshot.load_fifteen;
        self.memory_used_bytes = snapshot.memory_used_bytes;
        self.memory_total_bytes = snapshot.memory_total_bytes;
        self.memory_pressure_level = snapshot.memory_pressure_level;
        self.memory_pressure_percent = snapshot.memory_pressure_percent;
        self.uptime = Duration::from_secs(snapshot.uptime_secs);
        self.warmed_up = snapshot.is_warmed_up;
    }
}

/// Map XNU `kern.memorystatus_vm_pressure_level` flags (1=Normal, 2=Warning, 4=Critical)
/// to 0/1/2 matching Activity Monitor's green/yellow/red states.
#[cfg(any(target_os = "macos", test))]
fn map_pressure_level(raw: u32) -> Option<u8> {
    match raw {
        1 => Some(0),
        2 => Some(1),
        4 => Some(2),
        _ => None,
    }
}

/// Map XNU `kern.memorystatus_level` (0..=100 available budget) to Activity Monitor's
/// memory pressure percentage (`100 - level`).
#[cfg(any(target_os = "macos", test))]
fn map_pressure_percent(raw: u32) -> Option<u8> {
    u8::try_from(raw).ok().and_then(|v| 100u8.checked_sub(v))
}

#[cfg(target_os = "macos")]
fn sysctl_u32(name: &str) -> Option<u32> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut val: u32 = 0;
    let mut size = std::mem::size_of::<u32>();
    let ret = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut val as *mut u32 as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (ret == 0).then_some(val)
}

/// Compute macOS used & total physical memory in bytes matching Activity Monitor
/// (App Memory + Wired + Compressed, excluding reclaimable file cache & purgeable pages).
#[cfg(target_os = "macos")]
fn macos_activity_monitor_memory() -> Option<(u64, u64)> {
    let mut total: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let ret = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as _,
            &mut total as *mut u64 as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 || total == 0 {
        return None;
    }

    let mut count: u32 = libc::HOST_VM_INFO64_COUNT as _;
    let mut stats = unsafe { std::mem::zeroed::<libc::vm_statistics64>() };
    #[allow(deprecated)]
    let ret = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            &mut stats as *mut _ as *mut _,
            &mut count,
        )
    };
    if ret != 0 {
        return None;
    }

    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }

    let used_pages = (stats.active_count as u64)
        .saturating_add(stats.inactive_count as u64)
        .saturating_add(stats.wire_count as u64)
        .saturating_add(stats.speculative_count as u64)
        .saturating_add(stats.compressor_page_count as u64)
        .saturating_sub(stats.purgeable_count as u64)
        .saturating_sub(stats.external_page_count as u64);

    let used = used_pages.saturating_mul(page_size as u64).min(total);
    Some((used, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_kernel_memory_pressure_flags() {
        assert_eq!(map_pressure_level(1), Some(0)); // Normal (green)
        assert_eq!(map_pressure_level(2), Some(1)); // Warning (yellow)
        assert_eq!(map_pressure_level(4), Some(2)); // Critical (red)
        assert_eq!(map_pressure_level(0), None);
        assert_eq!(map_pressure_level(3), None);
    }

    #[test]
    fn maps_kernel_memory_pressure_percent() {
        assert_eq!(map_pressure_percent(100), Some(0));
        assert_eq!(map_pressure_percent(41), Some(59));
        assert_eq!(map_pressure_percent(0), Some(100));
        assert_eq!(map_pressure_percent(101), None);
    }
}
