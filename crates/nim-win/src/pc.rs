//! Facts about this PC for the setup wizard: which Windows, how much memory, disk
//! and graphics memory, and whether the parts NIM leans on are there. Nothing here
//! needs administrator rights.

use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::core::PCWSTR;

use crate::{registry, wide};

const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
/// The WebView2 Runtime's client id, under EdgeUpdate's `Clients`.
const WEBVIEW2_CLIENT: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";

/// A graphics card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpu {
    pub name: String,
    /// Its own memory, in bytes (0 for one that shares the system's).
    pub vram: u64,
    /// PCI vendor: 0x10DE NVIDIA, 0x1002 AMD, 0x8086 Intel.
    pub vendor: u32,
}

impl Gpu {
    pub fn is_nvidia(&self) -> bool {
        self.vendor == 0x10DE
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PcFacts {
    /// `EditionID`, such as `Professional` or `Core` (Home).
    pub edition: String,
    /// `ProductName`; Windows 11 still says "Windows 10" here, see `windows_name`.
    pub product: String,
    /// `CurrentBuild`, such as 26100.
    pub build: u32,
    /// `DisplayVersion`, such as 24H2.
    pub display_version: String,
    /// Physical memory, in bytes.
    pub memory: u64,
    /// Free space on the system drive (where profiles and Roblox go), in bytes.
    pub disk_free: u64,
    pub system_drive: String,
    /// Hardware graphics cards, each once.
    pub gpus: Vec<Gpu>,
    /// Media Foundation and its H.264 decoder (missing on "N" editions without
    /// the Media Feature Pack).
    pub media_foundation: bool,
    /// The WebView2 Runtime's version, which the Roblox sign-in page needs.
    pub webview2: Option<String>,
}

impl PcFacts {
    /// "Windows 11 Pro", say: the product name with the right major version.
    pub fn windows_name(&self) -> String {
        if self.build >= 22_000 {
            self.product.replacen("Windows 10", "Windows 11", 1)
        } else {
            self.product.clone()
        }
    }
}

/// Reads them; parts that cannot be read are left empty or 0.
pub fn facts() -> PcFacts {
    let read = |value: &str| registry::read_string(CURRENT_VERSION, value).unwrap_or_default();
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let system32 = std::env::var("SystemRoot")
        .map(|root| std::path::PathBuf::from(root).join("System32"))
        .unwrap_or_else(|_| std::path::PathBuf::from(r"C:\Windows\System32"));
    PcFacts {
        edition: read("EditionID"),
        product: read("ProductName"),
        build: read("CurrentBuild").trim().parse().unwrap_or(0),
        display_version: read("DisplayVersion"),
        memory: memory(),
        disk_free: disk_free(&format!(r"{system_drive}\")),
        system_drive,
        gpus: gpus(),
        media_foundation: ["mfplat.dll", "msmpeg2vdec.dll"]
            .iter()
            .all(|dll| system32.join(dll).exists()),
        webview2: webview2(),
    }
}

fn memory() -> u64 {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    match unsafe { GlobalMemoryStatusEx(&mut status) } {
        Ok(()) => status.ullTotalPhys,
        Err(_) => 0,
    }
}

fn disk_free(root: &str) -> u64 {
    let root = wide(root);
    let mut free = 0u64;
    match unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), Some(&mut free), None, None) } {
        Ok(()) => free,
        Err(_) => 0,
    }
}

fn gpus() -> Vec<Gpu> {
    crate::adapters::hardware()
        .into_iter()
        .map(|a| Gpu {
            name: a.name,
            vram: a.vram,
            vendor: a.vendor_id,
        })
        .collect()
}

/// This PC in a few lines, for the start of a log: Windows' build, the memory and
/// every GPU with its driver. Errors on one PC and not another are mostly these.
pub fn summary() -> Vec<String> {
    let os = os_identity();
    let number = |n: Option<u32>| n.map_or_else(|| "?".to_owned(), |n| n.to_string());
    let machine = |m: Option<u16>| {
        m.map_or_else(
            || "unknown processor".to_owned(),
            nim_core::diagnostics::machine_name,
        )
    };
    let mut lines = vec![format!(
        "Windows {} {}, build {}.{}, {}, {} MB of memory",
        os.edition,
        os.display_version,
        number(os.build),
        number(os.ubr),
        machine(os.native_machine),
        memory() / (1024 * 1024),
    )];
    match crate::adapters::list() {
        Ok(gpus) if gpus.is_empty() => lines.push("no GPU".into()),
        Ok(gpus) => lines.extend(gpus.iter().map(|gpu| {
            format!(
                "GPU {} ({}{}), driver {}, {} MB of its own memory, LUID {:08X}:{:08X}",
                gpu.name,
                gpu.vendor,
                if gpu.software {
                    ", software"
                } else if gpu.copy {
                    ", the same card again for a virtual monitor"
                } else {
                    ""
                },
                gpu.driver.as_deref().unwrap_or("unknown"),
                gpu.vram / (1024 * 1024),
                gpu.luid >> 32,
                gpu.luid & 0xFFFF_FFFF,
            )
        })),
        Err(e) => lines.push(e),
    }
    lines
}

/// Installed for the machine (either registry view) or for this user only.
fn webview2() -> Option<String> {
    let keys = [
        format!(r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{WEBVIEW2_CLIENT}"),
        format!(r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{WEBVIEW2_CLIENT}"),
    ];
    let usable = |v: &String| !v.is_empty() && v != "0.0.0.0";
    keys.iter()
        .find_map(|key| registry::read_string(key, "pv").filter(usable))
        .or_else(|| {
            keys.iter()
                .find_map(|key| registry::read_current_user_string(key, "pv").filter(usable))
        })
}

const PRODUCT_OPTIONS: &str = r"SYSTEM\CurrentControlSet\Control\ProductOptions";

/// `ProductOptions\ProductType`: what kind of Windows this is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProductType {
    /// `WinNT`: a client edition (Windows 10, 11).
    Workstation,
    /// `ServerNT`.
    Server,
    /// `LanmanNT`: a server that is a domain controller.
    DomainController,
    /// Any other value, as read.
    Other(String),
    /// The value could not be read.
    Unknown,
}

/// Which Windows this is, read from the registry and the kernel. Nothing is inferred
/// from the build number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsIdentity {
    /// `ProductName` (Windows 11 still says "Windows 10"; see `PcFacts::windows_name`).
    pub product: String,
    /// `EditionID`, such as `Professional`.
    pub edition: String,
    /// `DisplayVersion`, such as `24H2`.
    pub display_version: String,
    /// `CurrentBuild`.
    pub build: Option<u32>,
    /// `UBR`, the update revision: the `1882` of `26100.1882`.
    pub ubr: Option<u32>,
    /// `InstallationType`, such as `Client` or `Server`.
    pub installation_type: Option<String>,
    pub product_type: ProductType,
    /// The processor's architecture, as an `IMAGE_FILE_MACHINE` value (0x8664 x64,
    /// 0xAA64 ARM64); `None` if Windows did not say.
    pub native_machine: Option<u16>,
    /// This process's architecture, in the same terms: the native one unless it
    /// runs under emulation.
    pub process_machine: Option<u16>,
}

/// Reads [`OsIdentity`]; parts that cannot be read are empty or `None`.
pub fn os_identity() -> OsIdentity {
    let text = |value: &str| registry::read_string(CURRENT_VERSION, value);
    let (process_machine, native_machine) = machines();
    OsIdentity {
        product: text("ProductName").unwrap_or_default(),
        edition: text("EditionID").unwrap_or_default(),
        display_version: text("DisplayVersion").unwrap_or_default(),
        build: text("CurrentBuild").and_then(|b| b.trim().parse().ok()),
        ubr: registry::read_dword(CURRENT_VERSION, "UBR"),
        installation_type: text("InstallationType"),
        product_type: match registry::read_string(PRODUCT_OPTIONS, "ProductType").as_deref() {
            Some(t) if t.eq_ignore_ascii_case("WinNT") => ProductType::Workstation,
            Some(t) if t.eq_ignore_ascii_case("ServerNT") => ProductType::Server,
            Some(t) if t.eq_ignore_ascii_case("LanmanNT") => ProductType::DomainController,
            Some(t) => ProductType::Other(t.to_string()),
            None => ProductType::Unknown,
        },
        native_machine,
        process_machine,
    }
}

/// This process's and the processor's architectures, from `IsWow64Process2`.
fn machines() -> (Option<u16>, Option<u16>) {
    use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE;
    use windows::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

    let mut process = IMAGE_FILE_MACHINE::default();
    let mut native = IMAGE_FILE_MACHINE::default();
    // SAFETY: the pseudo-handle of this process needs no closing, and both
    // out-parameters are valid for the call.
    match unsafe { IsWow64Process2(GetCurrentProcess(), &raw mut process, Some(&raw mut native)) } {
        Ok(()) => {
            let native = (native.0 != 0).then_some(native.0);
            // 0 (`IMAGE_FILE_MACHINE_UNKNOWN`) means "not emulated": native.
            let process = if process.0 == 0 {
                native
            } else {
                Some(process.0)
            };
            (process, native)
        }
        Err(_) => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_of_this_pc() {
        let os = os_identity();
        assert!(os.build.is_some_and(|b| b > 0), "{os:?}");
        assert!(!os.edition.is_empty(), "{os:?}");
        assert!(os.native_machine.is_some(), "{os:?}");
        assert!(os.process_machine.is_some(), "{os:?}");
        assert_ne!(os.product_type, ProductType::Unknown, "{os:?}");
    }
}
