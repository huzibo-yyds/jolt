use std::time::Duration;

use color_eyre::eyre::Result;

use crate::config::{self, config_path, UserConfig};
use crate::data::{BatteryData, PowerData, SystemInfo, SystemStatsData};

pub fn run() -> Result<()> {
    println!("jolt debug information");
    println!("{}", "=".repeat(60));

    println!("\n--- System Info ---");
    let sys_info = SystemInfo::new();
    println!("OS: {} {}", sys_info.os_name, sys_info.os_version);
    println!("Topology: {}", sys_info.cores_display());
    if let Ok(mut sys_stats) = SystemStatsData::new() {
        let _ = sys_stats.refresh();
        let pressure_str = match (
            sys_stats.memory_pressure_label(),
            sys_stats.memory_pressure_percent(),
        ) {
            (Some(label), Some(pct)) => format!("{} ({}%)", label, pct),
            (Some(label), None) => label.to_string(),
            _ => "N/A".to_string(),
        };
        println!(
            "Memory: {} (Pressure: {})",
            sys_stats.memory_formatted(),
            pressure_str
        );
    }
    if let Ok(output) = std::process::Command::new("system_profiler")
        .args(["SPHardwareDataType", "-json"])
        .output()
    {
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
            if let Some(hw) = json.get("SPHardwareDataType").and_then(|v| v.get(0)) {
                println!(
                    "Chip: {}",
                    hw.get("chip_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown")
                );
                println!(
                    "Model: {}",
                    hw.get("machine_model")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown")
                );
                println!(
                    "Cores: {}",
                    hw.get("number_processors")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown")
                );
            }
        }
    }

    println!("\n--- Battery Info ---");
    let battery = BatteryData::new()?;
    println!("Charge: {:.1}%", battery.charge_percent());
    println!("State: {}", battery.state_label());
    if let Some(watts) = battery.charging_watts() {
        println!("Charging at: {:.1}W", watts);
    }
    if let Some(charger) = battery.charger_watts() {
        println!("Charger: {}W", charger);
    }
    println!("Health: {:.1}%", battery.health_percent());
    println!(
        "Energy: {:.1}Wh / {:.1}Wh (Design: {:.1}Wh)",
        battery.energy_wh(),
        battery.max_capacity_wh(),
        battery.design_capacity_wh()
    );
    println!("Voltage: {:.2}V", battery.voltage_mv() as f32 / 1000.0);
    if let Some(temp) = battery.temperature_c() {
        println!("Temperature: {:.1}°C", temp);
    }
    if let Some(cycles) = battery.cycle_count() {
        println!("Cycles: {}", cycles);
    }
    if let Some(time) = battery.time_remaining_formatted() {
        println!("Time remaining: {}", time);
    }

    println!("\n--- Power Metrics ---");
    let mut power = PowerData::new()?;
    std::thread::sleep(Duration::from_millis(500));
    power.refresh()?;
    println!("CPU Power: {:.2}W", power.cpu_power_watts());
    println!("GPU Power: {:.2}W", power.gpu_power_watts());
    println!("Total Power: {:.2}W", power.total_power_watts());
    println!("Power Mode: {}", power.power_mode_label());

    println!("\n--- Config Paths ---");
    println!("Config: {}", config_path().display());
    println!("Cache: {}", config::cache_dir().display());

    println!("\n--- Current Config ---");
    let config = UserConfig::load();
    println!("{}", toml::to_string_pretty(&config)?);

    Ok(())
}
