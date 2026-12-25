#[cfg(target_os = "macos")]
use std::process::Command;
use sysinfo::{CpuRefreshKind, RefreshKind, System};

use crate::daemon::SystemSnapshot;

#[derive(Debug, Clone)]
pub struct SystemInfo {
    pub chip: String,
    pub os_name: String,
    pub os_version: String,
    pub p_cores: u32,
    pub e_cores: u32,
    pub cores_label: Option<String>,
}

impl SystemInfo {
    pub fn new() -> Self {
        let (chip, p_cores, e_cores, cores_label) = get_chip_info();
        let (os_name, os_version) = get_os_info();

        Self {
            chip,
            os_name,
            os_version,
            p_cores,
            e_cores,
            cores_label,
        }
    }

    pub fn cores_display(&self) -> String {
        if let Some(ref label) = self.cores_label {
            if !label.is_empty() {
                return label.clone();
            }
        }
        if self.p_cores > 0 && self.e_cores > 0 {
            format!("{}P+{}E", self.p_cores, self.e_cores)
        } else {
            format!("{}", self.p_cores + self.e_cores)
        }
    }

    pub fn update_from_snapshot(&mut self, snapshot: &SystemSnapshot) {
        self.chip = snapshot.chip.clone();
        self.os_name = snapshot.os_name.clone();
        self.os_version = snapshot.os_version.clone();
        self.p_cores = snapshot.p_cores;
        self.e_cores = snapshot.e_cores;
        self.cores_label = snapshot.cores_label.clone();
    }
}

fn get_chip_info() -> (String, u32, u32, Option<String>) {
    let mut system =
        System::new_with_specifics(RefreshKind::nothing().with_cpu(CpuRefreshKind::everything()));
    system.refresh_cpu_all();

    let cpus = system.cpus();
    let chip = if let Some(first_cpu) = cpus.first() {
        clean_chip_name(first_cpu.brand())
    } else {
        "Unknown".to_string()
    };

    // Query macOS perflevel topology (supports M1-M4 P+E, M5 S+E, M5 Pro/Max S+P, M6 S+P+E)
    #[cfg(target_os = "macos")]
    {
        let nperflevels = get_sysctl_int("hw.nperflevels").unwrap_or(2);
        let mut levels: Vec<(u32, Option<String>)> = Vec::new();
        for i in 0..nperflevels {
            if let Some(count) = get_sysctl_int(&format!("hw.perflevel{i}.physicalcpu")) {
                if count > 0 {
                    let name = get_sysctl_str(&format!("hw.perflevel{i}.name"));
                    levels.push((count, name));
                }
            }
        }

        if !levels.is_empty() {
            let p_cores = levels.first().map(|(c, _)| *c).unwrap_or(0);
            let e_cores = if levels.len() >= 2 {
                levels.last().map(|(c, _)| *c).unwrap_or(0)
            } else {
                0
            };
            let label = format_perflevel_label(&levels);
            return (chip, p_cores, e_cores, label);
        }
    }

    let physical_cores = System::physical_core_count().unwrap_or(cpus.len());

    // On non-macOS or if sysctl failed, treat all as P-cores
    (chip, physical_cores as u32, 0, None)
}

#[cfg(any(target_os = "macos", test))]
fn format_perflevel_label(levels: &[(u32, Option<String>)]) -> Option<String> {
    if levels.len() <= 1 {
        return levels.first().map(|(c, _)| c.to_string());
    }

    let parts: Option<Vec<String>> = levels
        .iter()
        .map(|(count, name)| {
            let tag = match name.as_deref()? {
                "Super" => "S",
                "Performance" => "P",
                "Efficiency" => "E",
                _ => return None,
            };
            Some(format!("{count}{tag}"))
        })
        .collect();

    parts.map(|p| p.join("+"))
}

fn clean_chip_name(name: &str) -> String {
    name.replace("Apple ", "").trim().to_string()
}

fn get_os_info() -> (String, String) {
    let name = System::name().unwrap_or_else(|| "Unknown".to_string());
    let version = System::os_version().unwrap_or_else(|| "Unknown".to_string());

    // Clean up macOS name
    let name = if name == "Darwin" {
        "macOS".to_string()
    } else {
        name
    };

    (name, version)
}

#[cfg(target_os = "macos")]
fn get_sysctl_int(key: &str) -> Option<u32> {
    let output = Command::new("sysctl").arg("-n").arg(key).output().ok()?;
    if output.status.success() {
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn get_sysctl_str(key: &str) -> Option<String> {
    let output = Command::new("sysctl").arg("-n").arg(key).output().ok()?;
    if output.status.success() {
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_apple_silicon_perflevel_labels() {
        // M1-M4
        let m4 = [(4, Some("Performance".into())), (6, Some("Efficiency".into()))];
        assert_eq!(format_perflevel_label(&m4).as_deref(), Some("4P+6E"));

        // M5 base
        let m5 = [(4, Some("Super".into())), (6, Some("Efficiency".into()))];
        assert_eq!(format_perflevel_label(&m5).as_deref(), Some("4S+6E"));

        // M5 Pro/Max
        let m5_max = [(6, Some("Super".into())), (12, Some("Performance".into()))];
        assert_eq!(format_perflevel_label(&m5_max).as_deref(), Some("6S+12P"));

        // M6 3-tier
        let m6 = [
            (2, Some("Super".into())),
            (4, Some("Performance".into())),
            (6, Some("Efficiency".into())),
        ];
        assert_eq!(format_perflevel_label(&m6).as_deref(), Some("2S+4P+6E"));
    }
}
