//! What NIM and what it runs costs the PC: CPU, memory, GPU, disk and network use of
//! its own programs, of Windows' Remote Desktop services, and of every program in each
//! instance's session (`Request::Resources`).
//!
//! The service reads it, as it can see every session's programs; the manager's
//! Resources window shows it.

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

/// One reading. CPU and GPU use are averages since the reading before, which may
/// have been asked by another window; the first reading has none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourceSnapshot {
    /// The service's clock when this was read, in Unix milliseconds.
    pub at_ms: i64,
    /// Time the averages cover; `None` on the first reading.
    pub interval_ms: Option<u64>,
    pub machine: MachineUsage,
    pub gpus: Vec<GpuUsage>,
    pub processes: Vec<ProcessUsage>,
    /// What could not be read, such as the GPU counters.
    #[serde(default)]
    pub problems: Vec<String>,
}

/// The whole PC.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineUsage {
    pub logical_cpus: u32,
    /// Of all logical processors, 0–100.
    pub cpu_percent: Option<f32>,
    pub memory_total: u64,
    pub memory_used: u64,
    /// Commit charge and its limit.
    pub commit_used: u64,
    pub commit_limit: u64,
}

/// One GPU.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuUsage {
    pub name: String,
    /// `HighPart << 32 | LowPart`.
    pub luid: u64,
    /// Its own memory (VRAM), and how much of it is in use.
    pub dedicated_total: u64,
    pub dedicated_used: Option<u64>,
    /// System memory the GPU is using.
    pub shared_used: Option<u64>,
    /// Busiest engine of each kind (`3D`, `VideoEncode`, `VideoDecode`, `Copy`,
    /// …), 0–100, busiest kind first.
    pub engines: Vec<(String, f32)>,
}

impl GpuUsage {
    /// Its busiest engine, as Task Manager shows a GPU's use.
    pub fn busiest(&self) -> Option<(&str, f32)> {
        self.engines
            .iter()
            .map(|(kind, percent)| (kind.as_str(), *percent))
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }
}

/// Why a program is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRole {
    /// `nexus-instance-manager-service.exe`.
    Service,
    /// `nexus-instance-manager.exe`, the manager.
    Manager,
    /// `nexus-instance-manager-agent.exe`, in an instance's session.
    Agent,
    /// WebView2, which draws the manager's browser windows (`msedgewebview2.exe`).
    Browser,
    /// Another NIM program, such as `nexus-instance-manager-setup.exe`.
    Nim,
    /// A Windows service host that runs Remote Desktop (`TermService` and its
    /// helpers).
    RemoteDesktop,
    /// Any other program in an instance's session: Roblox, its launcher, and
    /// Windows' own (dwm, csrss, rdpclip, …).
    Session,
}

/// One program.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessUsage {
    pub pid: u32,
    pub parent_pid: u32,
    /// Its executable's file name.
    pub name: String,
    pub session_id: u32,
    pub role: Option<ProcessRole>,
    /// The instance whose session it runs in.
    pub instance: Option<String>,
    /// Windows services it hosts, for `RemoteDesktop`.
    #[serde(default)]
    pub services: Vec<String>,
    /// Of all logical processors, 0–100, like Task Manager's Details tab.
    pub cpu_percent: Option<f32>,
    /// Memory the process has allocated for itself (commit charge).
    pub private_bytes: u64,
    /// Physical memory it uses now.
    pub working_set: u64,
    pub handles: u32,
    pub threads: u32,
    /// Its busiest GPU engine kind, summed over its engines of that kind, 0–100.
    pub gpu_percent: Option<f32>,
    pub gpu_engine: Option<String>,
    /// GPU memory: on the card, and in system memory.
    pub gpu_dedicated: u64,
    pub gpu_shared: u64,
    /// Bytes a second it reads from and writes to files, whether they come from the
    /// disk or from Windows' cache in memory (pipes count too).
    pub disk_rate: Option<u64>,
    /// Bytes a second it sends and receives, without traffic that stays on this PC.
    pub network_rate: Option<u64>,
}

impl ProcessRole {
    /// The role a NIM executable has, from its file name; `None` for anything
    /// that is not NIM's.
    pub fn of_nim(exe: &str) -> Option<Self> {
        let exe = exe.to_ascii_lowercase();
        let stem = exe.strip_suffix(".exe").unwrap_or(&exe);
        match stem {
            "nexus-instance-manager" => Some(Self::Manager),
            "nexus-instance-manager-service" => Some(Self::Service),
            "nexus-instance-manager-agent" => Some(Self::Agent),
            _ if stem.starts_with("nexus-instance-manager-") => Some(Self::Nim),
            _ => None,
        }
    }
}

/// The processes in `list` (process id, parent, file name) that are WebView2 started
/// by one of `managers`: its browser process, and the ones that starts in turn.
pub fn browser_processes<'a>(
    managers: &[u32],
    list: impl IntoIterator<Item = (u32, u32, &'a str)>,
) -> HashSet<u32> {
    let mut webviews: Vec<(u32, u32)> = list
        .into_iter()
        .filter(|(_, _, name)| name.eq_ignore_ascii_case("msedgewebview2.exe"))
        .map(|(pid, parent, _)| (pid, parent))
        .collect();
    let mut found = HashSet::new();
    loop {
        let before = webviews.len();
        webviews.retain(|(pid, parent)| {
            let ours = managers.contains(parent) || found.contains(parent);
            if ours {
                found.insert(*pid);
            }
            !ours
        });
        if webviews.len() == before {
            return found;
        }
    }
}

/// The process and byte count in an event of Windows' `Microsoft-Windows-Kernel-Network`
/// provider: `id` is the event's, `data` its payload. `None` for events that carry no
/// data sent or received, and for traffic that stays on this PC (such as NIM's Remote
/// Desktop connections).
///
/// Every such event starts with the process id, the size (both `u32`), and the
/// destination and source addresses, in network byte order.
pub fn network_event(id: u16, data: &[u8]) -> Option<(u32, u32)> {
    // TCP sent and received, then UDP; IPv4 and IPv6.
    let address = match id {
        10 | 11 | 42 | 43 => 4,
        26 | 27 | 58 | 59 => 16,
        _ => return None,
    };
    let number = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let (pid, size) = (number(0)?, number(4)?);
    let destination = data.get(8..8 + address)?;
    let source = data.get(8 + address..8 + 2 * address)?;
    // Loopback, or one of this PC's own addresses at both ends.
    (!is_loopback(destination) && !is_loopback(source) && destination != source)
        .then_some((pid, size))
}

fn is_loopback(address: &[u8]) -> bool {
    if let Ok(v4) = <[u8; 4]>::try_from(address) {
        return Ipv4Addr::from(v4).is_loopback();
    }
    <[u8; 16]>::try_from(address).is_ok_and(|v6| {
        let v6 = Ipv6Addr::from(v6);
        v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
    })
}

/// The Windows services that make up Remote Desktop: their host processes are
/// listed under Remote Desktop.
pub const REMOTE_DESKTOP_SERVICES: [&str; 3] = [
    "TermService",  // Remote Desktop Services: sessions, the RDP stack and encoding
    "UmRdpService", // Remote Desktop Services UserMode Port Redirector
    "SessionEnv",   // Remote Desktop Configuration
];

/// One value from the GPU performance counters, by the counter instance's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuCounterName<'a> {
    /// `None` for adapter-wide counters (`GPU Adapter Memory`).
    pub pid: Option<u32>,
    /// `HighPart << 32 | LowPart`.
    pub luid: u64,
    /// `eng_N`, for `GPU Engine`.
    pub engine: Option<u32>,
    /// `engtype_X`, for `GPU Engine`.
    pub engine_type: Option<&'a str>,
}

/// Parses a GPU counter instance name, such as
/// `pid_1234_luid_0x00000000_0x0000C2B1_phys_0_eng_3_engtype_VideoEncode`,
/// `pid_1234_luid_0x00000000_0x0000C2B1_phys_0` or
/// `luid_0x00000000_0x0000C2B1_phys_0`.
pub fn parse_gpu_counter(name: &str) -> Option<GpuCounterName<'_>> {
    let mut pid = None;
    let mut rest = name;
    if let Some(after) = rest.strip_prefix("pid_") {
        let end = after.find('_')?;
        pid = Some(after[..end].parse().ok()?);
        rest = &after[end + 1..];
    }
    let after = rest.strip_prefix("luid_")?;
    let mut parts = after.splitn(3, '_');
    let high = parse_hex(parts.next()?)?;
    let low = parse_hex(parts.next()?)?;
    let luid = (u64::from(high) << 32) | u64::from(low);
    let rest = parts.next().unwrap_or("");
    let engine = rest
        .split_once("eng_")
        .and_then(|(_, after)| after.split('_').next()?.parse().ok());
    let engine_type = rest.split_once("engtype_").map(|(_, kind)| kind);
    Some(GpuCounterName {
        pid,
        luid,
        engine,
        engine_type: engine_type.filter(|kind| !kind.is_empty()),
    })
}

fn parse_hex(text: &str) -> Option<u32> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    u32::from_str_radix(digits, 16).ok()
}

/// What a group of programs uses together.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub processes: usize,
    pub cpu_percent: f32,
    pub private_bytes: u64,
    pub working_set: u64,
    /// Summed over the programs' busiest engines, so it can exceed what one engine
    /// does; a rough share.
    pub gpu_percent: f32,
    pub gpu_dedicated: u64,
    pub gpu_shared: u64,
    /// Bytes a second.
    pub disk_rate: u64,
    pub network_rate: u64,
    pub handles: u64,
    pub threads: u64,
}

impl Totals {
    pub fn of<'a>(processes: impl IntoIterator<Item = &'a ProcessUsage>) -> Self {
        let mut totals = Self::default();
        for p in processes {
            totals.add(p);
        }
        totals
    }

    pub fn add(&mut self, p: &ProcessUsage) {
        self.processes += 1;
        self.cpu_percent += p.cpu_percent.unwrap_or(0.0);
        self.private_bytes += p.private_bytes;
        self.working_set += p.working_set;
        self.gpu_percent += p.gpu_percent.unwrap_or(0.0);
        self.gpu_dedicated += p.gpu_dedicated;
        self.gpu_shared += p.gpu_shared;
        self.disk_rate += p.disk_rate.unwrap_or(0);
        self.network_rate += p.network_rate.unwrap_or(0);
        self.handles += u64::from(p.handles);
        self.threads += u64::from(p.threads);
    }
}

/// Bytes for people: `812 KB`, `14.2 MB`, `3.10 GB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} B"),
        _ if value >= 100.0 => format!("{value:.0} {}", UNITS[unit]),
        _ if value >= 10.0 => format!("{value:.1} {}", UNITS[unit]),
        _ => format!("{value:.2} {}", UNITS[unit]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview2_counts_only_under_the_manager() {
        let list = [
            (30, 20, "msedgewebview2.exe"), // listed before its parent
            (20, 10, "msedgewebview2.exe"),
            (21, 10, "explorer.exe"),
            (40, 99, "msedgewebview2.exe"), // another app's
            (41, 40, "MSEDGEWEBVIEW2.EXE"),
        ];
        assert_eq!(browser_processes(&[10], list), HashSet::from([20, 30]));
        assert!(browser_processes(&[], list).is_empty());
    }

    fn event(pid: u32, size: u32, destination: &[u8], source: &[u8]) -> Vec<u8> {
        let mut data = [pid.to_le_bytes(), size.to_le_bytes()].concat();
        data.extend(destination);
        data.extend(source);
        data.extend([0; 12]); // ports, sequence number, connection id
        data
    }

    #[test]
    fn network_events_give_process_and_size() {
        let v4 = event(7, 1200, &[128, 116, 1, 2], &[192, 168, 1, 5]);
        for id in [10, 11, 42, 43] {
            assert_eq!(network_event(id, &v4), Some((7, 1200)));
        }
        assert_eq!(network_event(12, &v4), None, "a connection made");
        assert_eq!(network_event(10, &v4[..12]), None, "cut short");
        let public = "2606:4700::1111".parse::<Ipv6Addr>().unwrap().octets();
        let own = "2001:db8::5".parse::<Ipv6Addr>().unwrap().octets();
        let v6 = event(8, 90, &public, &own);
        assert_eq!(network_event(59, &v6), Some((8, 90)));
    }

    #[test]
    fn traffic_on_this_pc_does_not_count() {
        let remote_desktop = event(7, 1200, &[127, 0, 0, 2], &[127, 0, 0, 1]);
        assert_eq!(network_event(10, &remote_desktop), None);
        let own = event(7, 1200, &[192, 168, 1, 5], &[192, 168, 1, 5]);
        assert_eq!(network_event(11, &own), None);
        let v6 = Ipv6Addr::LOCALHOST.octets();
        assert_eq!(network_event(26, &event(7, 1, &v6, &v6)), None);
        let mapped = Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets();
        let other = Ipv4Addr::new(127, 0, 0, 2).to_ipv6_mapped().octets();
        assert_eq!(network_event(58, &event(7, 1, &mapped, &other)), None);
    }

    #[test]
    fn engine_counter_names_parse() {
        let parsed = parse_gpu_counter(
            "pid_1234_luid_0x00000000_0x0000C2B1_phys_0_eng_3_engtype_VideoEncode",
        )
        .unwrap();
        assert_eq!(parsed.pid, Some(1234));
        assert_eq!(parsed.luid, 0xC2B1);
        assert_eq!(parsed.engine, Some(3));
        assert_eq!(parsed.engine_type, Some("VideoEncode"));
    }

    #[test]
    fn process_memory_and_adapter_names_parse() {
        let process = parse_gpu_counter("pid_88_luid_0x00000001_0x0000ABCD_phys_0").unwrap();
        assert_eq!(process.pid, Some(88));
        assert_eq!(process.luid, (1 << 32) | 0xABCD);
        assert_eq!(process.engine_type, None);
        let adapter = parse_gpu_counter("luid_0x00000000_0x00010A2F_phys_0").unwrap();
        assert_eq!(adapter.pid, None);
        assert_eq!(adapter.luid, 0x10A2F);
        assert!(parse_gpu_counter("_Total").is_none());
        assert!(parse_gpu_counter("pid_x_luid_0x0_0x0").is_none());
    }

    #[test]
    fn nim_programs_are_recognised() {
        assert_eq!(
            ProcessRole::of_nim("nexus-instance-manager.exe"),
            Some(ProcessRole::Manager)
        );
        assert_eq!(
            ProcessRole::of_nim("Nexus-Instance-Manager-Service.exe"),
            Some(ProcessRole::Service)
        );
        assert_eq!(
            ProcessRole::of_nim("nexus-instance-manager-agent.exe"),
            Some(ProcessRole::Agent)
        );
        assert_eq!(
            ProcessRole::of_nim("nexus-instance-manager-setup.exe"),
            Some(ProcessRole::Nim)
        );
        assert_eq!(ProcessRole::of_nim("nimmore.exe"), None);
        assert_eq!(ProcessRole::of_nim("svchost.exe"), None);
    }

    #[test]
    fn bytes_read_naturally() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(14 * 1024 * 1024 + 200 * 1024), "14.2 MB");
        assert_eq!(format_bytes(300 * 1024 * 1024 * 1024), "300 GB");
    }
}
