//! The PC's GPUs, as DXGI lists them: for the Settings page's choice, the
//! setup wizard, the Resources window and the `video-backends` report.

use std::fmt;

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter,
    D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERTYPE,
};
pub use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIFactory4, IDXGIFactory6,
};
use windows::core::Interface;

/// Who made a GPU, from its PCI vendor ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Microsoft,
    Other(u32),
}

impl Vendor {
    pub fn from_pci(id: u32) -> Self {
        match id {
            0x10DE => Self::Nvidia,
            0x1002 | 0x1022 => Self::Amd,
            0x8086 => Self::Intel,
            0x1414 => Self::Microsoft,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for Vendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nvidia => f.write_str("NVIDIA"),
            Self::Amd => f.write_str("AMD"),
            Self::Intel => f.write_str("Intel"),
            Self::Microsoft => f.write_str("Microsoft"),
            Self::Other(id) => write!(f, "vendor {id:04X}"),
        }
    }
}

/// A GPU as DXGI lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub vendor: Vendor,
    /// The PCI vendor ID `vendor` was read from.
    pub vendor_id: u32,
    /// DXGI's LUID packed as `HighPart << 32 | LowPart`, as Media Foundation
    /// reports it.
    pub luid: u64,
    /// Its own memory, in bytes (0 for one that shares the system's).
    pub vram: u64,
    pub software: bool,
    /// Another listing of a card that is also there itself: the adapter of a virtual
    /// monitor (an indirect display, such as Jump Desktop's) has the name and memory
    /// of the card that draws for it, under a LUID of its own, and comes and goes
    /// with the monitor.
    pub copy: bool,
    /// Its driver's version as Device Manager shows it, such as `32.0.15.6094`;
    /// `None` if Windows does not say.
    pub driver: Option<String>,
}

/// Every GPU DXGI lists, each once, software ones included.
///
/// # Errors
///
/// When DXGI cannot be asked for its adapters.
pub fn list() -> Result<Vec<Adapter>, String> {
    let mut adapters: Vec<Adapter> = Vec::new();
    // SAFETY: plain COM calls; the descriptions are copied out.
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("cannot list GPUs: {e}"))?;
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let luid = pack_luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
            if adapters.iter().any(|a| a.luid == luid) {
                continue;
            }
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            adapters.push(Adapter {
                name: String::from_utf16_lossy(&desc.Description[..end]),
                vendor: Vendor::from_pci(desc.VendorId),
                vendor_id: desc.VendorId,
                luid,
                vram: desc.DedicatedVideoMemory as u64,
                software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
                copy: indirect_display(desc.AdapterLuid),
                driver: adapter
                    .CheckInterfaceSupport(&IDXGIDevice::IID)
                    .ok()
                    .map(driver_version),
            });
        }
    }
    mark_copies(&mut adapters);
    Ok(adapters)
}

/// Leaves `copy` (so far: is an indirect display's adapter) only on those whose card
/// is in the list itself.
fn mark_copies(adapters: &mut [Adapter]) {
    let cards: Vec<(String, u32, u64)> = adapters
        .iter()
        .filter(|a| !a.copy && !a.software)
        .map(|a| (a.name.clone(), a.vendor_id, a.vram))
        .collect();
    for a in adapters.iter_mut().filter(|a| a.copy) {
        a.copy = cards
            .iter()
            .any(|(name, vendor, vram)| (name, *vendor, *vram) == (&a.name, a.vendor_id, a.vram));
    }
}

/// Whether Windows says the adapter with `luid` is an indirect display's; `false` if
/// it does not say.
fn indirect_display(luid: LUID) -> bool {
    /// `IndirectDisplayDevice` in `D3DKMT_ADAPTERTYPE`: its seventh bit.
    const INDIRECT_DISPLAY: u32 = 1 << 6;
    let mut open = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: luid,
        hAdapter: 0,
    };
    let mut kind = 0u32;
    // SAFETY: `open` and `query` live across the calls; the kernel writes the 4 bytes of
    // `D3DKMT_ADAPTERTYPE` (a union over one u32) into `kind`; the handle is closed once.
    unsafe {
        if D3DKMTOpenAdapterFromLuid(&mut open).is_err() {
            return false;
        }
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: open.hAdapter,
            Type: KMTQAITYPE_ADAPTERTYPE,
            pPrivateDriverData: (&raw mut kind).cast(),
            PrivateDriverDataSize: size_of::<u32>() as u32,
        };
        let asked = D3DKMTQueryAdapterInfo(&mut query);
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
            hAdapter: open.hAdapter,
        });
        asked.is_ok() && kind & INDIRECT_DISPLAY != 0
    }
}

/// The four parts of a driver's version, 16 bits each.
fn driver_version(packed: i64) -> String {
    let part = |shift: u32| (packed >> shift) & 0xFFFF;
    format!("{}.{}.{}.{}", part(48), part(32), part(16), part(0))
}

/// The hardware GPUs, each card once; none if they cannot be listed.
pub fn hardware() -> Vec<Adapter> {
    hardware_and_copies()
        .into_iter()
        .filter(|a| !a.copy)
        .collect()
}

/// As [`hardware`], with a card's other listings (`Adapter::copy`): what Windows
/// itself chooses from.
pub fn hardware_and_copies() -> Vec<Adapter> {
    list()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| !a.software)
        .collect()
}

pub fn pack_luid(high: i32, low: u32) -> u64 {
    (u64::from(high as u32) << 32) | u64::from(low)
}

/// The GPUs the Settings page offers: every hardware adapter.
pub fn gpu_choices() -> Vec<nim_core::performance::GpuChoice> {
    hardware()
        .into_iter()
        .map(|a| nim_core::performance::GpuChoice {
            vendor: a.vendor.to_string(),
            name: a.name,
        })
        .collect()
}

/// The LUID of the hardware GPU named `name`, as the Settings page names it;
/// `None` if there is no such GPU now (or `name` is `None`): the default then.
/// Of several with that name, the default GPU if it is one: the manager's window
/// draws with that one.
pub fn find_gpu(name: Option<&str>) -> Option<LUID> {
    let name = name?;
    let named: Vec<u64> = hardware()
        .into_iter()
        .filter(|a| a.name == name)
        .map(|a| a.luid)
        .collect();
    let default = default_gpu().map(|(high, low)| pack_luid(high, low));
    let luid = default
        .filter(|luid| named.contains(luid))
        .or_else(|| named.first().copied())?;
    Some(LUID {
        LowPart: luid as u32,
        HighPart: (luid >> 32) as i32,
    })
}

/// The LUID (high part, low part) of the GPU the service uses when none is chosen.
pub fn default_gpu() -> Option<(i32, u32)> {
    // SAFETY: a plain COM call; the description is copied out.
    let luid = unsafe { by_luid(None).ok()?.GetDesc1() }.ok()?.AdapterLuid;
    Some((luid.HighPart, luid.LowPart))
}

/// The highest-performance GPU, not another listing of it (`Adapter::copy`).
fn highest_performance() -> windows::core::Result<IDXGIAdapter1> {
    let copies: Vec<u64> = hardware_and_copies()
        .into_iter()
        .filter(|a| a.copy)
        .map(|a| a.luid)
        .collect();
    // SAFETY: plain COM calls; the descriptions are copied out.
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory6>()?;
        let nth = |i| {
            factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                i,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            )
        };
        if !copies.is_empty() {
            let mut index = 0;
            while let Ok(adapter) = nth(index) {
                index += 1;
                let listed = adapter
                    .GetDesc1()
                    .map(|d| pack_luid(d.AdapterLuid.HighPart, d.AdapterLuid.LowPart));
                if listed.is_ok_and(|luid| !copies.contains(&luid)) {
                    return Ok(adapter);
                }
            }
        }
        nth(0)
    }
}

/// The GPU with `luid`, or the highest-performance one.
pub(crate) fn by_luid(luid: Option<LUID>) -> windows::core::Result<IDXGIAdapter1> {
    match luid {
        // SAFETY: plain COM calls.
        Some(luid) => unsafe { CreateDXGIFactory1::<IDXGIFactory4>()?.EnumAdapterByLuid(luid) },
        None => highest_performance(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luids_pack_as_media_foundation_reports_them() {
        assert_eq!(pack_luid(0, 0x1234), 0x1234);
        assert_eq!(pack_luid(1, 2), (1 << 32) | 2);
        assert_eq!(pack_luid(-1, 0), 0xFFFF_FFFF_0000_0000);
    }

    #[test]
    fn driver_versions_read_as_device_manager_shows_them() {
        let packed = (32 << 48) | (15 << 16) | 6094;
        assert_eq!(driver_version(packed), "32.0.15.6094");
    }

    #[test]
    fn a_virtual_monitors_adapter_is_a_copy_only_beside_its_card() {
        let gpu = |name: &str, luid, copy| Adapter {
            name: name.into(),
            vendor: Vendor::Nvidia,
            vendor_id: 0x10DE,
            luid,
            vram: 12 << 30,
            software: false,
            copy,
            driver: None,
        };
        let copies = |mut list: Vec<Adapter>| {
            mark_copies(&mut list);
            list.iter().map(|a| a.copy).collect::<Vec<_>>()
        };
        let (card, screen) = (gpu("RTX", 1, false), gpu("RTX", 2, true));
        assert_eq!(copies(vec![screen.clone(), card.clone()]), [true, false]);
        assert_eq!(copies(vec![screen]), [false], "the only listing");
        assert_eq!(copies(vec![card.clone(), gpu("RTX", 3, false)]), [false; 2]);
        assert_eq!(copies(vec![card, gpu("iGPU", 4, true)]), [false; 2]);
    }

    #[test]
    fn each_gpu_is_listed_once_and_found_by_name() {
        let all = list().expect("DXGI lists GPUs");
        for (i, a) in all.iter().enumerate() {
            assert!(all[i + 1..].iter().all(|b| b.luid != a.luid), "{a:?}");
        }
        if let Some(gpu) = hardware().first() {
            let found = find_gpu(Some(&gpu.name)).expect("found by its name");
            assert_eq!(pack_luid(found.HighPart, found.LowPart), gpu.luid);
        }
        assert!(find_gpu(Some("no such GPU")).is_none());
        assert!(find_gpu(None).is_none());
    }
}
