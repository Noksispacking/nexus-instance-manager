//! Reads what NIM's programs, Remote Desktop's service hosts and the programs in
//! instance sessions use: CPU, memory and file reads and writes from each process, GPU
//! use from Windows' GPU performance counters (what Task Manager shows), network use
//! from Windows' network events. Run as the service, which
//! can open every session's processes.

use std::collections::HashMap;
use std::time::Instant;

use nim_core::resources::{
    GpuUsage, MachineUsage, ProcessRole, ProcessUsage, REMOTE_DESKTOP_SERVICES, ResourceSnapshot,
    browser_processes, parse_gpu_counter,
};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};

use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_NO_INSTANCE, PDH_CSTATUS_VALID_DATA, PDH_FMT,
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY,
    PDH_INVALID_DATA, PDH_MORE_DATA, PDH_NO_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetProcessHandleCount, GetProcessIoCounters,
    GetProcessTimes, GetSystemTimes, IO_COUNTERS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::PCWSTR;

use crate::net_trace::NetworkTrace;
use crate::wide;

/// Counter values over 100 are kept (a process on several engines of one kind).
const PDH_FMT_NOCAP100: u32 = 0x8000;

/// Keeps what the averages are measured from, between readings.
pub struct Sampler {
    previous: Option<Previous>,
    gpu: Result<GpuCounters, String>,
    /// GPUs from DXGI: name, LUID and VRAM size; read once.
    adapters: Vec<(String, u64, u64)>,
    /// Counts network use; `None` until read, and after [`Sampler::rest`].
    network: Option<Result<NetworkTrace, String>>,
}

struct Previous {
    at: Instant,
    /// Idle and busy time of all processors, in 100 ns.
    system: (u64, u64),
    /// Each process's creation time (ids are reused), CPU time, and bytes read and
    /// written, by process id.
    processes: HashMap<u32, (u64, u64, u64)>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        Self {
            previous: None,
            gpu: GpuCounters::open(),
            adapters: adapters(),
            network: None,
        }
    }

    /// Nobody reads for now: stops what costs something between readings. The next
    /// reading starts it again.
    pub fn rest(&mut self) {
        self.network = None;
    }

    /// Reads everything now. `sessions` maps each instance's session id to the
    /// instance's name: every program in those sessions is listed.
    pub fn sample(&mut self, sessions: &HashMap<u32, String>, at_ms: i64) -> ResourceSnapshot {
        let now = Instant::now();
        let cpus = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.max(1);
        let mut problems = Vec::new();

        let system = system_times();
        let previous = self.previous.take();
        let elapsed_100ns = previous
            .as_ref()
            .map(|p| now.duration_since(p.at).as_nanos() as u64 / 100)
            .filter(|&t| t > 0);
        let machine_cpu = match (&previous, system) {
            (Some(p), Some((idle, busy))) => {
                let idle = idle.saturating_sub(p.system.0);
                let busy = busy.saturating_sub(p.system.1);
                (idle + busy > 0).then(|| busy as f32 * 100.0 / (idle + busy) as f32)
            }
            _ => None,
        };

        let gpu = match &mut self.gpu {
            Ok(counters) => match counters.read() {
                Ok(reading) => Some(reading),
                Err(e) => {
                    problems.push(format!("GPU counters: {e}"));
                    None
                }
            },
            Err(e) => {
                problems.push(format!("GPU counters: {e}"));
                None
            }
        };

        // `None` as it starts: there is nothing to average yet.
        let network = match &mut self.network {
            Some(Ok(trace)) => Some(trace.rates()),
            Some(Err(_)) => None,
            none => {
                *none = Some(NetworkTrace::start());
                None
            }
        };
        if let Some(Err(e)) = &self.network {
            problems.push(format!("Network use: {e}"));
        }

        // Remote Desktop's service hosts, by process id.
        let mut rds: HashMap<u32, Vec<String>> = HashMap::new();
        for service in REMOTE_DESKTOP_SERVICES {
            if let Some(pid) = crate::scm::process_id(service) {
                rds.entry(pid).or_default().push(service.to_owned());
            }
        }

        let mut times = HashMap::new();
        let mut processes = Vec::new();
        match process_list() {
            Ok(list) => {
                let managers: Vec<u32> = list
                    .iter()
                    .filter(|e| ProcessRole::of_nim(&e.name) == Some(ProcessRole::Manager))
                    .map(|e| e.pid)
                    .collect();
                let browsers = browser_processes(
                    &managers,
                    list.iter().map(|e| (e.pid, e.parent, e.name.as_str())),
                );
                for entry in list {
                    let pid = entry.pid;
                    let session_id = session_of(pid);
                    let instance = session_id.and_then(|s| sessions.get(&s)).cloned();
                    let role = ProcessRole::of_nim(&entry.name)
                        .or_else(|| browsers.contains(&pid).then_some(ProcessRole::Browser))
                        .or_else(|| rds.contains_key(&pid).then_some(ProcessRole::RemoteDesktop))
                        .or_else(|| instance.is_some().then_some(ProcessRole::Session));
                    let Some(role) = role else { continue };
                    let mut usage = ProcessUsage {
                        pid,
                        parent_pid: entry.parent,
                        name: entry.name,
                        session_id: session_id.unwrap_or(u32::MAX),
                        role: Some(role),
                        instance,
                        services: rds.get(&pid).cloned().unwrap_or_default(),
                        threads: entry.threads,
                        network_rate: network
                            .as_ref()
                            .map(|rates| rates.get(&pid).copied().unwrap_or(0)),
                        ..ProcessUsage::default()
                    };
                    if let Some(counters) = open_process_counters(pid) {
                        usage.private_bytes = counters.private_bytes;
                        usage.working_set = counters.working_set;
                        usage.handles = counters.handles;
                        times.insert(pid, (counters.created, counters.cpu, counters.io));
                        if let (Some(p), Some(elapsed)) = (&previous, elapsed_100ns)
                            && let Some(&(created, cpu, io)) = p.processes.get(&pid)
                            && created == counters.created
                        {
                            let used = counters.cpu.saturating_sub(cpu);
                            usage.cpu_percent =
                                Some(used as f32 * 100.0 / (elapsed as f32 * cpus as f32));
                            let moved = counters.io.saturating_sub(io);
                            usage.disk_rate =
                                Some((moved as f64 * 10_000_000.0 / elapsed as f64) as u64);
                        }
                    }
                    if let Some(gpu) = &gpu {
                        if let Some(engines) = gpu.process_engines.get(&pid) {
                            if let Some((kind, percent)) =
                                engines.iter().max_by(|a, b| a.1.total_cmp(b.1))
                            {
                                usage.gpu_percent = Some(percent.min(100.0) as f32);
                                usage.gpu_engine = Some(kind.clone());
                            }
                        } else if gpu.rates_ready {
                            usage.gpu_percent = Some(0.0);
                        }
                        if let Some(&(dedicated, shared)) = gpu.process_memory.get(&pid) {
                            usage.gpu_dedicated = dedicated;
                            usage.gpu_shared = shared;
                        }
                    }
                    processes.push(usage);
                }
            }
            Err(e) => problems.push(format!("cannot list processes: {e}")),
        }

        let gpus = self
            .adapters
            .iter()
            .map(|(name, luid, total)| {
                let mut usage = GpuUsage {
                    name: name.clone(),
                    luid: *luid,
                    dedicated_total: *total,
                    ..GpuUsage::default()
                };
                if let Some(gpu) = &gpu {
                    if let Some(&(dedicated, shared)) = gpu.adapter_memory.get(luid) {
                        usage.dedicated_used = Some(dedicated);
                        usage.shared_used = Some(shared);
                    }
                    if let Some(engines) = gpu.adapter_engines.get(luid) {
                        usage.engines = engines.clone();
                    }
                }
                usage
            })
            .collect();

        let memory = memory_status();
        if let Some((idle, busy)) = system {
            self.previous = Some(Previous {
                at: now,
                system: (idle, busy),
                processes: times,
            });
        }
        ResourceSnapshot {
            at_ms,
            interval_ms: elapsed_100ns.map(|t| t / 10_000),
            machine: MachineUsage {
                logical_cpus: cpus,
                cpu_percent: machine_cpu,
                memory_total: memory.ullTotalPhys,
                memory_used: memory.ullTotalPhys.saturating_sub(memory.ullAvailPhys),
                commit_used: memory
                    .ullTotalPageFile
                    .saturating_sub(memory.ullAvailPageFile),
                commit_limit: memory.ullTotalPageFile,
            },
            gpus,
            processes,
            problems,
        }
    }
}

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// Idle and busy time of all processors together, in 100 ns.
fn system_times() -> Option<(u64, u64)> {
    let (mut idle, mut kernel, mut user) = Default::default();
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    let idle = filetime(idle);
    // Kernel time includes idle time.
    let busy = (filetime(kernel) + filetime(user)).saturating_sub(idle);
    Some((idle, busy))
}

fn memory_status() -> MEMORYSTATUSEX {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let _ = unsafe { GlobalMemoryStatusEx(&mut status) };
    status
}

fn session_of(pid: u32) -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut session) }
        .ok()
        .map(|()| session)
}

/// The Windows sessions that run a process whose image name is one of `names`
/// (case ignored), such as `RobloxPlayerBeta.exe`, each once. Reads the
/// system's process list; no process is opened, so it works without
/// administrator rights.
///
/// # Errors
///
/// When Windows cannot list the processes.
pub fn sessions_running(names: &[&str]) -> windows::core::Result<Vec<u32>> {
    let mut sessions: Vec<u32> = process_list()?
        .into_iter()
        .filter(|entry| names.iter().any(|n| n.eq_ignore_ascii_case(&entry.name)))
        .filter_map(|entry| session_of(entry.pid))
        .collect();
    sessions.sort_unstable();
    sessions.dedup();
    Ok(sessions)
}

/// Whether process `pid` runs, also one this user may not open.
///
/// # Errors
///
/// When Windows cannot list the processes.
pub fn is_running(pid: u32) -> windows::core::Result<bool> {
    Ok(process_list()?.iter().any(|entry| entry.pid == pid))
}

struct Entry {
    pid: u32,
    parent: u32,
    threads: u32,
    name: String,
}

fn process_list() -> windows::core::Result<Vec<Entry>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)? };
    let snapshot = Owned(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut list = Vec::new();
    let mut next = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while next.is_ok() {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        list.push(Entry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            threads: entry.cntThreads,
            name: String::from_utf16_lossy(&entry.szExeFile[..end]),
        });
        next = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    Ok(list)
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct ProcessCounters {
    created: u64,
    /// Kernel and user time, in 100 ns.
    cpu: u64,
    /// Bytes read and written.
    io: u64,
    private_bytes: u64,
    working_set: u64,
    handles: u32,
}

fn open_process_counters(pid: u32) -> Option<ProcessCounters> {
    if pid == 0 {
        return None; // the idle process
    }
    let process =
        Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .ok()?;
    let mut memory = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let memory_read = unsafe {
        GetProcessMemoryInfo(
            process.0,
            (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            memory.cb,
        )
    }
    .is_ok();
    let mut io = IO_COUNTERS::default();
    let _ = unsafe { GetProcessIoCounters(process.0, &mut io) };
    let mut handles = 0u32;
    let _ = unsafe { GetProcessHandleCount(process.0, &mut handles) };
    Some(ProcessCounters {
        created: filetime(created),
        cpu: filetime(kernel) + filetime(user),
        io: io.ReadTransferCount.saturating_add(io.WriteTransferCount),
        private_bytes: if memory_read {
            memory.PrivateUsage as u64
        } else {
            0
        },
        working_set: if memory_read {
            memory.WorkingSetSize as u64
        } else {
            0
        },
        handles,
    })
}

/// Hardware GPUs: name, LUID and VRAM size.
fn adapters() -> Vec<(String, u64, u64)> {
    crate::adapters::hardware()
        .into_iter()
        .map(|a| (a.name, a.luid, a.vram))
        .collect()
}

/// Windows' GPU performance counters, kept open so utilization can be measured
/// between readings.
struct GpuCounters {
    query: PDH_HQUERY,
    engine: PDH_HCOUNTER,
    process_dedicated: PDH_HCOUNTER,
    process_shared: PDH_HCOUNTER,
    adapter_dedicated: PDH_HCOUNTER,
    adapter_shared: PDH_HCOUNTER,
    collected: bool,
}

// The query handle is only used by whoever holds the sampler (behind a mutex).
unsafe impl Send for GpuCounters {}

impl Drop for GpuCounters {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

struct GpuReading {
    /// Whether utilization covers an interval yet.
    rates_ready: bool,
    /// Per process: utilization per engine kind, summed over its engines of that kind.
    process_engines: HashMap<u32, HashMap<String, f64>>,
    /// Per process: dedicated and shared GPU memory.
    process_memory: HashMap<u32, (u64, u64)>,
    /// Per GPU: dedicated and shared memory in use.
    adapter_memory: HashMap<u64, (u64, u64)>,
    /// Per GPU: busiest engine of each kind, busiest first.
    adapter_engines: HashMap<u64, Vec<(String, f32)>>,
}

fn pdh_error(what: &str, status: u32) -> String {
    format!("{what} failed (PDH status 0x{status:08X})")
}

impl GpuCounters {
    fn open() -> Result<Self, String> {
        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != 0 {
            return Err(pdh_error("opening the counters", status));
        }
        let add = |path: &str| -> Result<PDH_HCOUNTER, String> {
            let path = wide(path);
            let mut counter = PDH_HCOUNTER::default();
            let status =
                unsafe { PdhAddEnglishCounterW(query, PCWSTR(path.as_ptr()), 0, &mut counter) };
            if status == 0 {
                Ok(counter)
            } else {
                Err(pdh_error("adding a GPU counter", status))
            }
        };
        let counters = (|| {
            Ok::<_, String>(Self {
                query,
                engine: add(r"\GPU Engine(*)\Utilization Percentage")?,
                process_dedicated: add(r"\GPU Process Memory(*)\Dedicated Usage")?,
                process_shared: add(r"\GPU Process Memory(*)\Shared Usage")?,
                adapter_dedicated: add(r"\GPU Adapter Memory(*)\Dedicated Usage")?,
                adapter_shared: add(r"\GPU Adapter Memory(*)\Shared Usage")?,
                collected: false,
            })
        })();
        if counters.is_err() {
            unsafe {
                PdhCloseQuery(query);
            }
        }
        counters
    }

    fn read(&mut self) -> Result<GpuReading, String> {
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != 0 {
            return Err(pdh_error("reading the counters", status));
        }
        let rates_ready = self.collected;
        self.collected = true;

        let mut process_engines: HashMap<u32, HashMap<String, f64>> = HashMap::new();
        // Per GPU, per engine: its kind and utilization summed over processes.
        let mut engines: HashMap<(u64, u32), (String, f64)> = HashMap::new();
        if rates_ready {
            for (name, value) in
                counter_values(self.engine, PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100))?
            {
                let (CounterValue::Double(percent), Some(parsed)) =
                    (value, parse_gpu_counter(&name))
                else {
                    continue;
                };
                let (Some(pid), Some(kind)) = (parsed.pid, parsed.engine_type) else {
                    continue;
                };
                if let Some(engine) = parsed.engine {
                    let slot = engines
                        .entry((parsed.luid, engine))
                        .or_insert_with(|| (kind.to_owned(), 0.0));
                    slot.1 += percent;
                }
                if percent > 0.0 {
                    *process_engines
                        .entry(pid)
                        .or_default()
                        .entry(kind.to_owned())
                        .or_default() += percent;
                }
            }
        }
        let mut adapter_engines: HashMap<u64, Vec<(String, f32)>> = HashMap::new();
        for ((luid, _), (kind, percent)) in engines {
            let list = adapter_engines.entry(luid).or_default();
            let percent = percent.min(100.0) as f32;
            match list.iter_mut().find(|(k, _)| *k == kind) {
                Some(slot) => slot.1 = slot.1.max(percent),
                None => list.push((kind, percent)),
            }
        }
        for list in adapter_engines.values_mut() {
            list.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        }

        let mut process_memory: HashMap<u32, (u64, u64)> = HashMap::new();
        for (counter, shared) in [(self.process_dedicated, false), (self.process_shared, true)] {
            for (name, value) in counter_values(counter, PDH_FMT_LARGE)? {
                let (CounterValue::Large(bytes), Some(parsed)) = (value, parse_gpu_counter(&name))
                else {
                    continue;
                };
                let Some(pid) = parsed.pid else { continue };
                let slot = process_memory.entry(pid).or_default();
                let bytes = bytes.max(0) as u64;
                if shared {
                    slot.1 += bytes;
                } else {
                    slot.0 += bytes;
                }
            }
        }
        let mut adapter_memory: HashMap<u64, (u64, u64)> = HashMap::new();
        for (counter, shared) in [(self.adapter_dedicated, false), (self.adapter_shared, true)] {
            for (name, value) in counter_values(counter, PDH_FMT_LARGE)? {
                let (CounterValue::Large(bytes), Some(parsed)) = (value, parse_gpu_counter(&name))
                else {
                    continue;
                };
                let slot = adapter_memory.entry(parsed.luid).or_default();
                let bytes = bytes.max(0) as u64;
                if shared {
                    slot.1 += bytes;
                } else {
                    slot.0 += bytes;
                }
            }
        }
        Ok(GpuReading {
            rates_ready,
            process_engines,
            process_memory,
            adapter_memory,
            adapter_engines,
        })
    }
}

enum CounterValue {
    Double(f64),
    Large(i64),
}

/// Every instance of a wildcard counter, by instance name. Instances without
/// valid data (such as a rate's first reading) are left out.
fn counter_values(
    counter: PDH_HCOUNTER,
    format: PDH_FMT,
) -> Result<Vec<(String, CounterValue)>, String> {
    let mut items: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> = Vec::new();
    let mut count = 0u32;
    // The instance list can grow between the two calls: retry a few times.
    for _ in 0..4 {
        let mut bytes = 0u32;
        let status =
            unsafe { PdhGetFormattedCounterArrayW(counter, format, &mut bytes, &mut count, None) };
        match status {
            PDH_MORE_DATA => {}
            // Nothing to read: no instances (no process on the GPU), or no data
            // yet.
            0 | PDH_CSTATUS_NO_INSTANCE | PDH_NO_DATA | PDH_INVALID_DATA => {
                return Ok(Vec::new());
            }
            _ => return Err(pdh_error("reading a GPU counter", status)),
        }
        // The buffer holds the items followed by their names: allocate it as items
        // so it is aligned for them.
        let len = (bytes as usize).div_ceil(size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>());
        items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); len];
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                format,
                &mut bytes,
                &mut count,
                Some(items.as_mut_ptr()),
            )
        };
        if status == 0 {
            break;
        }
        if status != PDH_MORE_DATA {
            return Err(pdh_error("reading a GPU counter", status));
        }
        count = 0;
    }
    let mut values = Vec::with_capacity(count as usize);
    for item in items.iter().take(count as usize) {
        let status = item.FmtValue.CStatus;
        if status != PDH_CSTATUS_VALID_DATA && status != PDH_CSTATUS_NEW_DATA {
            continue;
        }
        // The names point into `items`, which outlives this loop.
        let name = unsafe { item.szName.to_string() }.unwrap_or_default();
        let value = unsafe {
            if format.0 & PDH_FMT_LARGE.0 != 0 {
                CounterValue::Large(item.FmtValue.Anonymous.largeValue)
            } else {
                CounterValue::Double(item.FmtValue.Anonymous.doubleValue)
            }
        };
        values.push((name, value));
    }
    Ok(values)
}
