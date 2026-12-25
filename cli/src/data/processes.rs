use color_eyre::eyre::Result;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
#[cfg(target_os = "macos")]
use sysinfo::Pid;
use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

use crate::config::cache_dir;
use crate::daemon::{KillSignal, ProcessSnapshot, ProcessState as ProtocolProcessState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessState {
    Running,
    Sleeping,
    Idle,
    Stopped,
    Zombie,
    #[default]
    Unknown,
}

impl From<ProcessStatus> for ProcessState {
    fn from(status: ProcessStatus) -> Self {
        match status {
            ProcessStatus::Run => ProcessState::Running,
            ProcessStatus::Sleep => ProcessState::Sleeping,
            ProcessStatus::Idle => ProcessState::Idle,
            ProcessStatus::Stop => ProcessState::Stopped,
            ProcessStatus::Zombie => ProcessState::Zombie,
            _ => ProcessState::Unknown,
        }
    }
}

impl From<ProtocolProcessState> for ProcessState {
    fn from(state: ProtocolProcessState) -> Self {
        match state {
            ProtocolProcessState::Running => ProcessState::Running,
            ProtocolProcessState::Sleeping => ProcessState::Sleeping,
            ProtocolProcessState::Idle => ProcessState::Idle,
            ProtocolProcessState::Stopped => ProcessState::Stopped,
            ProtocolProcessState::Zombie => ProcessState::Zombie,
            ProtocolProcessState::Unknown => ProcessState::Unknown,
        }
    }
}

impl From<ProcessSnapshot> for ProcessInfo {
    fn from(snapshot: ProcessSnapshot) -> Self {
        Self {
            pid: snapshot.pid,
            name: snapshot.name,
            command: snapshot.command,
            command_args: snapshot.command_args,
            cpu_usage: snapshot.cpu_usage,
            memory_mb: snapshot.memory_mb,
            energy_impact: snapshot.energy_impact,
            parent_pid: snapshot.parent_pid,
            children: snapshot
                .children
                .map(|c| c.into_iter().map(ProcessInfo::from).collect()),
            is_killable: snapshot.is_killable,
            disk_read_bytes: snapshot.disk_read_bytes,
            disk_write_bytes: snapshot.disk_write_bytes,
            status: snapshot.status.into(),
            run_time_secs: snapshot.run_time_secs,
            total_cpu_time_secs: snapshot.total_cpu_time_secs,
        }
    }
}

impl ProcessState {
    pub fn as_char(&self) -> char {
        match self {
            ProcessState::Running => 'R',
            ProcessState::Sleeping => 'S',
            ProcessState::Idle => 'I',
            ProcessState::Stopped => 'T',
            ProcessState::Zombie => 'Z',
            ProcessState::Unknown => '?',
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub command_args: String,
    pub cpu_usage: f32,
    pub memory_mb: f64,
    pub energy_impact: f32,
    pub parent_pid: Option<u32>,
    pub children: Option<Vec<ProcessInfo>>,
    pub is_killable: bool,
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
    pub status: ProcessState,
    pub run_time_secs: u64,
    pub total_cpu_time_secs: u64,
}

pub struct ProcessData {
    system: System,
    pub processes: Vec<ProcessInfo>,
    display_name_cache: HashMap<String, String>,
    excluded_processes: Vec<String>,
}

impl ProcessData {
    pub fn new() -> Result<Self> {
        Self::with_exclusions(Vec::new())
    }

    pub fn with_exclusions(excluded: Vec<String>) -> Result<Self> {
        let system = System::new();

        let display_name_cache = load_display_name_cache();

        let mut data = Self {
            system,
            processes: Vec::new(),
            display_name_cache,
            excluded_processes: excluded,
        };

        data.refresh()?;
        Ok(data)
    }

    fn is_excluded(&self, name: &str, pid: u32) -> bool {
        if pid == 1 {
            return true;
        }

        let name_lower = name.to_lowercase();
        if name_lower == "launchd" {
            return true;
        }

        for excluded in &self.excluded_processes {
            if name_lower == excluded.to_lowercase() {
                return true;
            }
        }

        false
    }

    pub fn refresh(&mut self) -> Result<()> {
        let refresh_kind = ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_disk_usage()
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet);
        self.system
            .refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind);

        let mut process_map: HashMap<u32, ProcessInfo> = HashMap::new();
        let mut children_map: HashMap<u32, Vec<ProcessInfo>> = HashMap::new();
        let mut cache_dirty = false;

        for (pid, process) in self.system.processes() {
            let pid_u32 = pid.as_u32();
            let binary_name = process.name().to_string_lossy().to_string();

            if self.is_excluded(&binary_name, pid_u32) {
                continue;
            }

            let parent_pid = process.parent().map(|p| p.as_u32());

            let cpu = process.cpu_usage();
            let memory_mb = process.memory() as f64 / (1024.0 * 1024.0);

            let energy_impact = calculate_energy_impact(cpu, memory_mb as f32);
            let exe_path = process.exe().map(|p| p.to_path_buf());

            let (mut display_name, cache_updated) = if let Some(ref path) = exe_path {
                let path_str = path.to_string_lossy().to_string();
                if let Some(cached) = self.display_name_cache.get(&path_str) {
                    (cached.clone(), false)
                } else {
                    let name = get_app_display_name(path).unwrap_or_else(|| binary_name.clone());
                    self.display_name_cache.insert(path_str, name.clone());
                    (name, true)
                }
            } else {
                (binary_name.clone(), false)
            };

            if cache_updated {
                cache_dirty = true;
            }

            let is_killable = is_process_killable(pid_u32, &binary_name);

            let disk_usage = process.disk_usage();
            let status = ProcessState::from(process.status());
            let run_time_secs = process.run_time();
            // `sysinfo::Process::accumulated_cpu_time()` returns milliseconds.
            let total_cpu_time_secs = process.accumulated_cpu_time() / 1000;

            let raw_args = process
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let mut command_args = if !raw_args.is_empty() {
                raw_args
            } else if let Some(ref path) = exe_path {
                path.to_string_lossy().to_string()
            } else {
                binary_name.clone()
            };

            // On macOS, attribute `.xpc` helper services (e.g. WebKit.WebContent,
            // MTLCompilerService) to their responsible host application.
            #[cfg(target_os = "macos")]
            if exe_path
                .as_deref()
                .is_some_and(|p| p.to_string_lossy().contains(".xpc/"))
            {
                if let Some(rpid) = responsible_pid(pid_u32) {
                    if rpid != pid_u32 {
                        if let Some((host_name, host_cache_updated)) =
                            resolve_host_app_name(&self.system, rpid, &mut self.display_name_cache)
                        {
                            if host_cache_updated {
                                cache_dirty = true;
                            }
                            let (attributed_name, attributed_cmd) = format_xpc_attribution(
                                &display_name,
                                &command_args,
                                &host_name,
                                rpid,
                            );
                            display_name = attributed_name;
                            command_args = attributed_cmd;
                        }
                    }
                }
            }

            let info = ProcessInfo {
                pid: pid_u32,
                name: display_name,
                command: binary_name.clone(),
                command_args,
                cpu_usage: cpu,
                memory_mb,
                energy_impact,
                parent_pid,
                children: None,
                is_killable,
                disk_read_bytes: disk_usage.read_bytes,
                disk_write_bytes: disk_usage.written_bytes,
                status,
                run_time_secs,
                total_cpu_time_secs,
            };

            process_map.insert(pid_u32, info.clone());

            if let Some(parent) = parent_pid {
                children_map.entry(parent).or_default().push(info);
            }
        }

        if cache_dirty {
            save_display_name_cache(&self.display_name_cache);
        }

        let mut top_processes: Vec<ProcessInfo> = Vec::new();

        for (pid, mut process) in process_map {
            if let Some(children) = children_map.remove(&pid) {
                let total_energy: f32 = children.iter().map(|c| c.energy_impact).sum();
                process.energy_impact += total_energy * 0.3;

                let mut sorted_children = children;
                sorted_children.sort_by(|a, b| {
                    b.energy_impact
                        .partial_cmp(&a.energy_impact)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });

                if !sorted_children.is_empty() {
                    process.children = Some(sorted_children);
                }
            }

            if process.energy_impact >= 0.5 {
                top_processes.push(process);
            }
        }

        top_processes.sort_by(|a, b| {
            b.energy_impact
                .partial_cmp(&a.energy_impact)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        self.processes = top_processes.into_iter().take(50).collect();

        Ok(())
    }

    pub fn kill_process(&self, pid: u32, signal: KillSignal) -> Result<()> {
        use std::process::Command;

        let output = Command::new("kill")
            .args([signal.as_arg(), &pid.to_string()])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(color_eyre::eyre::eyre!(
                "Failed to kill process {}: {}",
                pid,
                stderr.trim()
            ));
        }

        Ok(())
    }

    pub fn update_from_snapshots(&mut self, snapshots: Vec<ProcessSnapshot>) {
        self.processes = snapshots.into_iter().map(ProcessInfo::from).collect();
    }
}

fn calculate_energy_impact(cpu_usage: f32, memory_mb: f32) -> f32 {
    let cpu_factor = cpu_usage * 0.8;
    let memory_factor = (memory_mb / 100.0).min(20.0) * 0.2;

    cpu_factor + memory_factor
}

const SYSTEM_PROCESSES: &[&str] = &[
    "kernel_task",
    "launchd",
    "WindowServer",
    "loginwindow",
    "SystemUIServer",
    "Dock",
    "Finder",
    "coreaudiod",
    "configd",
    "mds",
    "mds_stores",
    "mdworker",
    "diskarbitrationd",
    "notifyd",
    "powerd",
    "opendirectoryd",
    "securityd",
    "trustd",
    "cfprefsd",
    "coreservicesd",
    "distnoted",
    "usbd",
    "hidd",
    "bluetoothd",
    "airportd",
    "watchdogd",
    "fseventsd",
    "kextd",
    "UserEventAgent",
    "sandboxd",
    "syslogd",
    "logd",
    "spindump",
    "init",
];

fn is_process_killable(pid: u32, name: &str) -> bool {
    if pid == 0 || pid == 1 {
        return false;
    }

    let name_lower = name.to_lowercase();
    for sys_proc in SYSTEM_PROCESSES {
        if name_lower == sys_proc.to_lowercase() {
            return false;
        }
    }

    true
}

fn get_app_display_name(exe_path: &Path) -> Option<String> {
    let path_str = exe_path.to_string_lossy();
    let binary_name = exe_path.file_name()?.to_string_lossy().to_string();

    let app_idx = path_str.find(".app/")?;
    let app_bundle_path = &path_str[..app_idx + 4];

    let info_plist_path = format!("{}/Contents/Info.plist", app_bundle_path);
    let plist_value = plist::Value::from_file(&info_plist_path).ok()?;
    let dict = plist_value.as_dictionary()?;

    let base_name = ["CFBundleDisplayName", "CFBundleName"]
        .into_iter()
        .find_map(|key| {
            dict.get(key)
                .and_then(|v| v.as_string())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })?;

    let suffix = get_process_suffix(&binary_name, &path_str);
    if let Some(s) = suffix {
        Some(format!("{} {}", base_name, s))
    } else {
        Some(base_name)
    }
}

fn get_process_suffix(binary_name: &str, path: &str) -> Option<&'static str> {
    let binary_lower = binary_name.to_lowercase();
    let path_lower = path.to_lowercase();

    if binary_lower.contains("helper") {
        if path_lower.contains("renderer") || binary_lower.contains("renderer") {
            return Some("Helper (Renderer)");
        } else if path_lower.contains("gpu") || binary_lower.contains("gpu") {
            return Some("Helper (GPU)");
        } else if path_lower.contains("plugin") || binary_lower.contains("plugin") {
            return Some("Helper (Plugin)");
        } else if path_lower.contains("network") || binary_lower.contains("network") {
            return Some("Helper (Network)");
        } else {
            return Some("Helper");
        }
    }

    if binary_lower.contains("renderer") {
        return Some("Renderer");
    }

    if binary_lower.contains("web content") || path_lower.contains("webcontent") {
        return Some("Web Content");
    }

    if binary_lower.contains("gpu") && !binary_lower.contains("helper") {
        return Some("GPU Process");
    }

    if binary_lower.contains("extension") {
        return Some("Extension");
    }

    None
}

fn display_name_cache_path() -> std::path::PathBuf {
    cache_dir().join("display_names.json")
}

fn load_display_name_cache() -> HashMap<String, String> {
    let path = display_name_cache_path();
    if !path.exists() {
        return HashMap::new();
    }

    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

fn save_display_name_cache(cache: &HashMap<String, String>) {
    let path = display_name_cache_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    if let Ok(content) = serde_json::to_string(cache) {
        let _ = fs::write(path, content);
    }
}

/// Look up the responsible host PID for an XPC/helper process via macOS `libquarantine`.
/// Loaded dynamically once via `dlopen`/`dlsym` so builds remain SDK-agnostic and
/// runtime calls incur near-zero overhead.
#[cfg(target_os = "macos")]
fn responsible_pid(pid: u32) -> Option<u32> {
    use std::sync::OnceLock;

    type FnType = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;
    static FN: OnceLock<Option<FnType>> = OnceLock::new();

    let func = (*FN.get_or_init(|| unsafe {
        let handle = libc::dlopen(
            c"/usr/lib/system/libquarantine.dylib".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if handle.is_null() {
            return None;
        }
        let sym = libc::dlsym(
            handle,
            c"responsibility_get_pid_responsible_for_pid".as_ptr(),
        );
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut libc::c_void, FnType>(sym))
    }))?;

    let rpid = unsafe { func(pid as libc::pid_t) };
    (rpid > 0).then_some(rpid as u32)
}

#[cfg(target_os = "macos")]
fn resolve_host_app_name(
    system: &System,
    rpid: u32,
    display_name_cache: &mut HashMap<String, String>,
) -> Option<(String, bool)> {
    let host_proc = system.process(Pid::from_u32(rpid))?;
    let host_bin = host_proc.name().to_string_lossy().to_string();

    if let Some(exe_path) = host_proc.exe() {
        let path_str = exe_path.to_string_lossy();
        if let Some(appex_name) = extract_appex_host_name(&path_str) {
            return Some((appex_name, false));
        }

        if let Some(cached) = display_name_cache.get(path_str.as_ref()) {
            return Some((cached.clone(), false));
        }

        if let Some(name) = get_app_display_name(exe_path) {
            display_name_cache.insert(path_str.into_owned(), name.clone());
            return Some((name, true));
        }
    }

    (!host_bin.is_empty()).then_some((host_bin, false))
}

#[cfg(any(target_os = "macos", test))]
fn extract_appex_host_name(path_str: &str) -> Option<String> {
    let appex_end = path_str.find(".appex/")?;
    let before = &path_str[..appex_end];
    let appex_stem = before.rsplit('/').next()?.trim();
    if appex_stem.is_empty() {
        return None;
    }

    if let Some(app_end) = before.find(".app/") {
        if let Some(app_stem) = before[..app_end].rsplit('/').next() {
            let app_stem = app_stem.trim();
            if !app_stem.is_empty()
                && !appex_stem
                    .to_lowercase()
                    .contains(&app_stem.to_lowercase())
            {
                return Some(format!("{}/{}", app_stem, appex_stem));
            }
        }
    }

    Some(appex_stem.to_string())
}

#[cfg(any(target_os = "macos", test))]
fn shorten_xpc_name(name: &str) -> &str {
    name.strip_prefix("com.apple.").unwrap_or(name)
}

#[cfg(any(target_os = "macos", test))]
fn format_xpc_attribution(
    display_name: &str,
    command_args: &str,
    host_name: &str,
    host_pid: u32,
) -> (String, String) {
    let short = shorten_xpc_name(display_name);
    let attributed_name = if short.to_lowercase().contains(&host_name.to_lowercase()) {
        short.to_string()
    } else {
        format!("{} [{}]", short, host_name)
    };
    let attributed_cmd = format!("[via {} ({})] {}", host_name, host_pid, command_args);
    (attributed_name, attributed_cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_appex_host_names() {
        assert_eq!(
            extract_appex_host_name(
                "/Applications/Obsidian.app/Contents/PlugIns/ObsidianQuickLook.appex/Contents/MacOS/ObsidianQuickLook"
            ).as_deref(),
            Some("ObsidianQuickLook")
        );
        assert_eq!(
            extract_appex_host_name(
                "/Applications/MyApp.app/Contents/PlugIns/QuickLookExt.appex/Contents/MacOS/QuickLookExt"
            ).as_deref(),
            Some("MyApp/QuickLookExt")
        );
        assert_eq!(
            extract_appex_host_name("/Applications/WeChat.app/Contents/MacOS/WeChat"),
            None
        );
    }

    #[test]
    fn formats_xpc_attribution_cleanly() {
        let (name, cmd) = format_xpc_attribution(
            "com.apple.WebKit.WebContent",
            "/System/Library/Frameworks/WebKit.framework/WebContent",
            "ObsidianQuickLook",
            99579,
        );
        assert_eq!(name, "WebKit.WebContent [ObsidianQuickLook]");
        assert_eq!(
            cmd,
            "[via ObsidianQuickLook (99579)] /System/Library/Frameworks/WebKit.framework/WebContent"
        );

        let (name2, cmd2) = format_xpc_attribution(
            "MTLCompilerService",
            "/System/Library/Frameworks/Metal.framework/MTLCompilerService",
            "WeChat",
            14351,
        );
        assert_eq!(name2, "MTLCompilerService [WeChat]");
        assert!(cmd2.starts_with("[via WeChat (14351)] "));
    }
}
