//! The structure of a PE32 or PE32+ image: headers, security flags, sections, data
//! directories, imports, exports and version resource.
//!
//! [`inspect`] works on bytes already in memory; [`inspect_file`] reads a file
//! (at most [`Limits::max_file_bytes`]) and hashes it. Headers that cannot be read
//! are an error; a broken import, export or version table only marks that
//! [`Part`] as malformed, so the rest of the report survives.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use object::LittleEndian as LE;
use object::pe::{self as raw, ImageNtHeaders32, ImageNtHeaders64};
use object::read::pe::{
    ExportTarget, ImageNtHeaders, ImageOptionalHeader, Import, PeFile, ResourceDirectory,
    ResourceDirectoryEntryData, ResourceNameOrId, SectionTable,
};
use serde::{Deserialize, Serialize};

use crate::hash::{self, Sha256};
use crate::version::{self, VersionInfo};

const DOS_HEADER_SIZE: usize = 64;
const PE_SIGNATURE: &[u8; 4] = b"PE\0\0";
const FILE_HEADER_SIZE: usize = 20;
const SECTION_HEADER_SIZE: usize = 40;
const PE32_MAGIC: u16 = 0x10b;
const PE32_PLUS_MAGIC: u16 = 0x20b;
const RT_VERSION: u16 = 16;
const IMAGE_FILE_DLL: u16 = 0x2000;

/// Why bytes are not a usable PE image.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PeError {
    /// The bytes are some other kind of data.
    #[error("not a PE image: {0}")]
    NotPe(&'static str),
    /// The bytes end before `what`.
    #[error("truncated PE image: the {what} is cut off")]
    Truncated { what: &'static str },
    /// A PE image, but with an optional header this crate does not read (a ROM
    /// image, say), identified by its magic number.
    #[error("unsupported PE optional header magic {0:#x}")]
    UnsupportedFormat(u16),
    /// A structure that points outside the image or contradicts itself.
    #[error("malformed PE image: {0}")]
    Malformed(String),
}

/// Why a file could not be inspected at all.
#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    /// Larger than [`Limits::max_file_bytes`]. It was still hashed.
    #[error("{path} is {size} bytes, more than the {limit} inspected")]
    TooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
        sha256: Sha256,
    },
}

/// Bounds on what one inspection reads and reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Files larger than this are hashed but not parsed.
    pub max_file_bytes: u64,
    /// Imported functions listed, over all libraries.
    pub max_imports: usize,
    /// Exports listed.
    pub max_exports: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 256 * 1024 * 1024,
            max_imports: 20_000,
            max_exports: 20_000,
        }
    }
}

/// One table that may be absent or broken without losing the rest of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Part<T> {
    Present(T),
    /// The image has no such table.
    Absent,
    /// The table is there but cannot be read; why.
    Malformed(String),
}

impl<T> Part<T> {
    /// The table, when it was read.
    pub fn present(&self) -> Option<&T> {
        match self {
            Self::Present(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeFormat {
    /// 32-bit optional header (magic 0x10b).
    Pe32,
    /// 64-bit optional header (magic 0x20b).
    Pe32Plus,
}

/// `IMAGE_FILE_HEADER.Machine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Machine {
    X86,
    X64,
    Arm64,
    /// 32-bit ARM Thumb-2 (`ARMNT`).
    Arm,
    Other(u16),
}

impl Machine {
    pub fn from_raw(value: u16) -> Self {
        match value {
            0x014c => Self::X86,
            0x8664 => Self::X64,
            0xaa64 => Self::Arm64,
            0x01c4 => Self::Arm,
            other => Self::Other(other),
        }
    }

    /// The `IMAGE_FILE_MACHINE` value.
    pub fn raw(self) -> u16 {
        match self {
            Self::X86 => 0x014c,
            Self::X64 => 0x8664,
            Self::Arm64 => 0xaa64,
            Self::Arm => 0x01c4,
            Self::Other(raw) => raw,
        }
    }
}

/// Security-relevant `DllCharacteristics` bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityFlags {
    /// `DYNAMIC_BASE` (0x40): may be relocated (ASLR).
    pub aslr: bool,
    /// `HIGH_ENTROPY_VA` (0x20): 64-bit ASLR.
    pub high_entropy_va: bool,
    /// `NX_COMPAT` (0x100): data execution prevention.
    pub nx: bool,
    /// `GUARD_CF` (0x4000): Control Flow Guard.
    pub control_flow_guard: bool,
    /// `FORCE_INTEGRITY` (0x80): Windows checks the signature when loading it.
    pub force_integrity: bool,
    /// `NO_SEH` (0x400): no structured exception handlers.
    pub no_seh: bool,
}

impl SecurityFlags {
    pub fn from_raw(flags: u16) -> Self {
        Self {
            aslr: flags & 0x0040 != 0,
            high_entropy_va: flags & 0x0020 != 0,
            nx: flags & 0x0100 != 0,
            control_flow_guard: flags & 0x4000 != 0,
            force_integrity: flags & 0x0080 != 0,
            no_seh: flags & 0x0400 != 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionInfo {
    /// Up to 8 bytes, lossily decoded; long names (`/4`) are shown as stored.
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw_offset: u32,
    pub raw_size: u32,
    /// `IMAGE_SCN_*` bits.
    pub characteristics: u32,
}

/// The sixteen standard data directories, by index.
const DIRECTORY_NAMES: [&str; 16] = [
    "export",
    "import",
    "resource",
    "exception",
    "security",
    "base_relocation",
    "debug",
    "architecture",
    "global_ptr",
    "tls",
    "load_config",
    "bound_import",
    "iat",
    "delay_import",
    "clr_runtime",
    "reserved",
];

/// One non-empty data directory. For `security` the address is a file offset,
/// as the format defines it; for the rest it is an RVA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDirectoryInfo {
    pub index: usize,
    pub name: String,
    pub address: u32,
    pub size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportedFunction {
    Name { name: String, hint: u16 },
    Ordinal(u16),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedLibrary {
    pub name: String,
    /// From the delay-load table rather than the import table.
    pub delay_load: bool,
    pub functions: Vec<ImportedFunction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Imports {
    pub libraries: Vec<ImportedLibrary>,
    /// Functions in all libraries, including any left out by
    /// [`Limits::max_imports`].
    pub total_functions: usize,
    /// Whether some were left out.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportTargetInfo {
    /// RVA of the exported code or data.
    Address(u32),
    /// Forwarded, as `OTHER.Function` or `OTHER.#12`.
    Forward(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportEntry {
    pub ordinal: u16,
    pub name: Option<String>,
    pub target: ExportTargetInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exports {
    /// The DLL name the export directory records, if readable.
    pub dll_name: Option<String>,
    pub entries: Vec<ExportEntry>,
    pub total: usize,
    pub truncated: bool,
}

/// The inspected structure of one PE image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeReport {
    pub format: PeFormat,
    pub machine: Machine,
    /// `IMAGE_FILE_HEADER.Characteristics`.
    pub characteristics: u16,
    pub is_dll: bool,
    /// `TimeDateStamp`; for reproducible builds this is a hash, not a time.
    pub timestamp: u32,
    pub image_base: u64,
    /// RVA of the entry point; 0 when there is none (common for resource DLLs).
    pub entry_rva: u32,
    pub size_of_image: u32,
    pub checksum: u32,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub security: SecurityFlags,
    pub sections: Vec<SectionInfo>,
    pub data_directories: Vec<DataDirectoryInfo>,
    pub imports: Part<Imports>,
    pub exports: Part<Exports>,
    pub version: Part<VersionInfo>,
    /// Oddities that do not stop inspection, such as an entry point outside every
    /// section.
    pub warnings: Vec<String>,
}

/// A file's size, digest and, when it parsed, its PE structure.
#[derive(Debug, Clone)]
pub struct FileReport {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: Sha256,
    pub pe: Result<PeReport, PeError>,
}

/// Inspects a PE image already in memory, with the default [`Limits`].
///
/// # Errors
///
/// When the DOS header, PE signature, file header, optional header or section
/// table cannot be read; see [`PeError`].
pub fn inspect(bytes: &[u8]) -> Result<PeReport, PeError> {
    inspect_with(bytes, Limits::default())
}

/// As [`inspect`], with explicit limits on the lists reported.
///
/// # Errors
///
/// As [`inspect`].
pub fn inspect_with(bytes: &[u8], limits: Limits) -> Result<PeReport, PeError> {
    match check_headers(bytes)? {
        PeFormat::Pe32 => {
            let file = PeFile::<ImageNtHeaders32>::parse(bytes).map_err(malformed)?;
            Ok(report(&file, bytes, PeFormat::Pe32, limits))
        }
        PeFormat::Pe32Plus => {
            let file = PeFile::<ImageNtHeaders64>::parse(bytes).map_err(malformed)?;
            Ok(report(&file, bytes, PeFormat::Pe32Plus, limits))
        }
    }
}

/// Reads, hashes and inspects the file at `path`. A file larger than
/// `limits.max_file_bytes` is hashed by streaming but not parsed.
///
/// # Errors
///
/// [`InspectError::Io`] when the file cannot be opened or read, and
/// [`InspectError::TooLarge`] as above. A file that is not a valid PE image is not
/// an error here: it is a [`FileReport`] whose `pe` is the [`PeError`].
pub fn inspect_file(path: &Path, limits: Limits) -> Result<FileReport, InspectError> {
    let io_error = |source| InspectError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = File::open(path).map_err(io_error)?;
    let size = file.metadata().map_err(io_error)?.len();
    if size > limits.max_file_bytes {
        let sha256 = hash::sha256_reader(&mut file).map_err(io_error)?;
        return Err(InspectError::TooLarge {
            path: path.to_path_buf(),
            size,
            limit: limits.max_file_bytes,
            sha256,
        });
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    // `take` guards against a file that grows between the size check and the read.
    file.take(limits.max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > limits.max_file_bytes {
        return Err(InspectError::TooLarge {
            path: path.to_path_buf(),
            size: bytes.len() as u64,
            limit: limits.max_file_bytes,
            sha256: hash::sha256_bytes(&bytes),
        });
    }
    Ok(FileReport {
        path: path.to_path_buf(),
        size: bytes.len() as u64,
        sha256: hash::sha256_bytes(&bytes),
        pe: inspect_with(&bytes, limits),
    })
}

fn malformed(error: object::read::Error) -> PeError {
    PeError::Malformed(error.to_string())
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at.checked_add(2)?)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at.checked_add(4)?)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Walks the headers far enough to tell "not a PE image" and "cut off" apart, which
/// `object` reports only as text, and to pick the optional header's width.
fn check_headers(bytes: &[u8]) -> Result<PeFormat, PeError> {
    if bytes.len() < 2 {
        return Err(PeError::Truncated { what: "DOS header" });
    }
    if &bytes[..2] != b"MZ" {
        return Err(PeError::NotPe("no MZ signature"));
    }
    if bytes.len() < DOS_HEADER_SIZE {
        return Err(PeError::Truncated { what: "DOS header" });
    }
    let nt = read_u32(bytes, 0x3c).unwrap_or(0) as usize;
    let signature = bytes
        .get(nt..nt.saturating_add(4))
        .ok_or(PeError::Truncated {
            what: "PE signature",
        })?;
    if signature != PE_SIGNATURE {
        return Err(PeError::NotPe("no PE signature at e_lfanew"));
    }
    let file_header = nt + 4;
    if bytes.len() < file_header + FILE_HEADER_SIZE {
        return Err(PeError::Truncated {
            what: "file header",
        });
    }
    let sections = read_u16(bytes, file_header + 2).unwrap_or(0) as usize;
    let optional_size = read_u16(bytes, file_header + 16).unwrap_or(0) as usize;
    let optional = file_header + FILE_HEADER_SIZE;
    let magic = read_u16(bytes, optional).ok_or(PeError::Truncated {
        what: "optional header",
    })?;
    let format = match magic {
        PE32_MAGIC => PeFormat::Pe32,
        PE32_PLUS_MAGIC => PeFormat::Pe32Plus,
        other => return Err(PeError::UnsupportedFormat(other)),
    };
    if bytes.len() < optional + optional_size {
        return Err(PeError::Truncated {
            what: "optional header",
        });
    }
    if bytes.len() < optional + optional_size + sections * SECTION_HEADER_SIZE {
        return Err(PeError::Truncated {
            what: "section table",
        });
    }
    Ok(format)
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn report<Pe: ImageNtHeaders>(
    file: &PeFile<'_, Pe>,
    bytes: &[u8],
    format: PeFormat,
    limits: Limits,
) -> PeReport {
    let nt = file.nt_headers();
    let header = nt.file_header();
    let optional = nt.optional_header();
    let characteristics = header.characteristics.get(LE).0;
    let dll_characteristics = optional.dll_characteristics().0;
    let section_table = file.section_table();

    let sections: Vec<SectionInfo> = section_table
        .iter()
        .map(|s| SectionInfo {
            name: lossy(s.raw_name()),
            virtual_address: s.virtual_address.get(LE),
            virtual_size: s.virtual_size.get(LE),
            raw_offset: s.pointer_to_raw_data.get(LE),
            raw_size: s.size_of_raw_data.get(LE),
            characteristics: s.characteristics.get(LE).0,
        })
        .collect();

    let data_directories = file
        .data_directories()
        .enumerate()
        .filter(|(_, d)| d.address_range() != (0, 0))
        .map(|(index, d)| {
            let (address, size) = d.address_range();
            DataDirectoryInfo {
                index,
                name: DIRECTORY_NAMES.get(index).unwrap_or(&"unknown").to_string(),
                address,
                size,
            }
        })
        .collect::<Vec<_>>();

    let entry_rva = optional.address_of_entry_point();
    let size_of_image = optional.size_of_image();
    let mut warnings = Vec::new();
    if sections.is_empty() {
        warnings.push("the image has no sections".to_string());
    }
    if entry_rva != 0 && section_table.section_containing(entry_rva).is_none() {
        warnings.push(format!(
            "entry point {entry_rva:#x} is outside every section"
        ));
    }
    for section in &sections {
        let end = u64::from(section.raw_offset) + u64::from(section.raw_size);
        if section.raw_size != 0 && end > bytes.len() as u64 {
            warnings.push(format!(
                "section {} claims file bytes up to {end:#x}, past the end of the file ({:#x})",
                section.name,
                bytes.len()
            ));
        }
    }
    for dir in &data_directories {
        // The security directory holds a file offset, not an RVA.
        if dir.index != raw::IMAGE_DIRECTORY_ENTRY_SECURITY
            && u64::from(dir.address) + u64::from(dir.size) > u64::from(size_of_image)
        {
            warnings.push(format!(
                "{} directory ends past the image size ({size_of_image:#x})",
                dir.name
            ));
        }
    }

    PeReport {
        format,
        machine: Machine::from_raw(header.machine.get(LE).0),
        characteristics,
        is_dll: characteristics & IMAGE_FILE_DLL != 0,
        timestamp: header.time_date_stamp.get(LE),
        image_base: optional.image_base(),
        entry_rva,
        size_of_image,
        checksum: optional.check_sum(),
        subsystem: optional.subsystem().0,
        dll_characteristics,
        security: SecurityFlags::from_raw(dll_characteristics),
        sections,
        data_directories,
        imports: imports(file, limits),
        exports: exports(file, limits),
        version: version_part(file, bytes, &section_table),
        warnings,
    }
}

fn imports<Pe: ImageNtHeaders>(file: &PeFile<'_, Pe>, limits: Limits) -> Part<Imports> {
    let mut list = Imports {
        libraries: Vec::new(),
        total_functions: 0,
        truncated: false,
    };
    let regular = match regular_imports(file, limits, &mut list) {
        Ok(found) => found,
        Err(e) => return Part::Malformed(format!("import table: {e}")),
    };
    let delayed = match delay_imports(file, limits, &mut list) {
        Ok(found) => found,
        Err(e) => return Part::Malformed(format!("delay-load import table: {e}")),
    };
    if regular || delayed {
        Part::Present(list)
    } else {
        Part::Absent
    }
}

/// Adds `function` unless the limit is reached; counts it either way.
fn push_function(
    list: &mut Imports,
    functions: &mut Vec<ImportedFunction>,
    function: Import<'_>,
    limits: Limits,
) {
    list.total_functions += 1;
    if list.total_functions > limits.max_imports {
        list.truncated = true;
        return;
    }
    functions.push(match function {
        Import::Ordinal(ordinal) => ImportedFunction::Ordinal(ordinal),
        Import::Name(hint, name) => ImportedFunction::Name {
            name: lossy(name),
            hint,
        },
    });
}

fn regular_imports<Pe: ImageNtHeaders>(
    file: &PeFile<'_, Pe>,
    limits: Limits,
    list: &mut Imports,
) -> object::read::Result<bool> {
    let Some(table) = file.import_table()? else {
        return Ok(false);
    };
    let mut descriptors = table.descriptors()?;
    while let Some(descriptor) = descriptors.next()? {
        let name = lossy(table.name(descriptor.name.get(LE))?);
        // The lookup table, or the address table when a linker left the lookup
        // table out (it then holds the same entries until bound).
        let lookup = match descriptor.original_first_thunk.get(LE) {
            0 => descriptor.first_thunk.get(LE),
            address => address,
        };
        let mut functions = Vec::new();
        let mut thunks = table.thunks(lookup)?;
        while let Some(thunk) = thunks.next::<Pe>()? {
            push_function(list, &mut functions, table.import::<Pe>(thunk)?, limits);
        }
        list.libraries.push(ImportedLibrary {
            name,
            delay_load: false,
            functions,
        });
    }
    Ok(true)
}

fn delay_imports<Pe: ImageNtHeaders>(
    file: &PeFile<'_, Pe>,
    limits: Limits,
    list: &mut Imports,
) -> object::read::Result<bool> {
    let Some(table) = file.delay_load_import_table()? else {
        return Ok(false);
    };
    let mut descriptors = table.descriptors()?;
    while let Some(descriptor) = descriptors.next()? {
        let name = lossy(table.name(descriptor.dll_name_rva.get(LE))?);
        let mut functions = Vec::new();
        let mut thunks = table.thunks(descriptor.import_name_table_rva.get(LE))?;
        while let Some(thunk) = thunks.next::<Pe>()? {
            push_function(list, &mut functions, table.import::<Pe>(thunk)?, limits);
        }
        list.libraries.push(ImportedLibrary {
            name,
            delay_load: true,
            functions,
        });
    }
    Ok(true)
}

fn exports<Pe: ImageNtHeaders>(file: &PeFile<'_, Pe>, limits: Limits) -> Part<Exports> {
    let table = match file.export_table() {
        Ok(Some(table)) => table,
        Ok(None) => return Part::Absent,
        Err(e) => return Part::Malformed(format!("export table: {e}")),
    };
    let all = match table.exports() {
        Ok(all) => all,
        Err(e) => return Part::Malformed(format!("export table: {e}")),
    };
    let dll_name = table
        .name_from_pointer(table.directory().name.get(LE))
        .ok()
        .map(lossy);
    let total = all.len();
    let entries = all
        .into_iter()
        .take(limits.max_exports)
        .map(|export| ExportEntry {
            ordinal: export.ordinal.0,
            name: export.name.map(lossy),
            target: match export.target {
                ExportTarget::Address(rva) => ExportTargetInfo::Address(rva),
                ExportTarget::ForwardByName(dll, name) => {
                    ExportTargetInfo::Forward(format!("{}.{}", lossy(dll), lossy(name)))
                }
                ExportTarget::ForwardByOrdinal(dll, ordinal) => {
                    ExportTargetInfo::Forward(format!("{}.#{}", lossy(dll), ordinal.0))
                }
            },
        })
        .collect();
    Part::Present(Exports {
        dll_name,
        entries,
        total,
        truncated: total > limits.max_exports,
    })
}

fn version_part<Pe: ImageNtHeaders>(
    file: &PeFile<'_, Pe>,
    bytes: &[u8],
    sections: &SectionTable<'_>,
) -> Part<VersionInfo> {
    match version_bytes(file, bytes, sections) {
        Ok(None) => Part::Absent,
        Ok(Some(data)) => match version::parse_version_resource(data) {
            Ok(info) => Part::Present(info),
            Err(e) => Part::Malformed(e.to_string()),
        },
        Err(e) => Part::Malformed(e),
    }
}

/// The bytes of the first `RT_VERSION` resource: type 16, then the first name,
/// then the first language.
fn version_bytes<'data, Pe: ImageNtHeaders>(
    file: &PeFile<'data, Pe>,
    bytes: &'data [u8],
    sections: &SectionTable<'data>,
) -> Result<Option<&'data [u8]>, String> {
    let resources = |e: object::read::Error| format!("resource directory: {e}");
    let Some(directory) = file
        .data_directories()
        .resource_directory(bytes, sections)
        .map_err(resources)?
    else {
        return Ok(None);
    };
    let root = directory.root().map_err(resources)?;
    let Some(by_type) = root
        .entries
        .iter()
        .find(|e| matches!(e.name_or_id(), ResourceNameOrId::Id(RT_VERSION)))
    else {
        return Ok(None);
    };
    let Some(entry) = first_leaf(directory, by_type.data(directory).map_err(resources)?)? else {
        return Ok(None);
    };
    let rva = entry.offset_to_data.get(LE);
    let size = entry.size.get(LE) as usize;
    let data = sections
        .pe_data_at(bytes, rva)
        .ok_or_else(|| format!("version resource at {rva:#x} is outside every section"))?;
    data.get(..size).map(Some).ok_or_else(|| {
        format!(
            "version resource at {rva:#x} claims {size} bytes, {} available",
            data.len()
        )
    })
}

/// Follows first entries down at most two more levels (name, then language) to a
/// data entry.
fn first_leaf<'data>(
    directory: ResourceDirectory<'data>,
    mut node: ResourceDirectoryEntryData<'data>,
) -> Result<Option<&'data raw::ImageResourceDataEntry>, String> {
    for _ in 0..2 {
        match node {
            ResourceDirectoryEntryData::Data(entry) => return Ok(Some(entry)),
            ResourceDirectoryEntryData::Table(table) => {
                let Some(first) = table.entries.first() else {
                    return Ok(None);
                };
                node = first
                    .data(directory)
                    .map_err(|e| format!("resource directory: {e}"))?;
            }
        }
    }
    match node {
        ResourceDirectoryEntryData::Data(entry) => Ok(Some(entry)),
        ResourceDirectoryEntryData::Table(_) => {
            Err("version resource is nested deeper than type, name and language".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::{Export, PeBuilder, version_resource};

    fn sample(format: PeFormat, machine: u16) -> Vec<u8> {
        PeBuilder::new(format, machine)
            .dll()
            .text(&[0x48, 0x31, 0xc0, 0xc3])
            .imports(&[
                ("KERNEL32.dll", &[Some("GetTickCount"), Some("Sleep")]),
                ("WS2_32.dll", &[None]),
            ])
            .delay_imports(&[("USER32.dll", &[Some("MessageBoxW")])])
            .exports(
                "sample.dll",
                &[
                    Export::Code("Alpha", 0x1000),
                    Export::Code("Beta", 0x1002),
                    Export::Forward("Gamma", "OTHER.Delta"),
                ],
            )
            .version(version_resource(
                (1, 2, 3, 4),
                (1, 2, 0, 0),
                &[("CompanyName", "Example"), ("ProductName", "Sample")],
            ))
            .build()
    }

    #[test]
    fn pe32_plus_x64_full_report() {
        let bytes = sample(PeFormat::Pe32Plus, 0x8664);
        let report = inspect(&bytes).unwrap();
        assert_eq!(report.format, PeFormat::Pe32Plus);
        assert_eq!(report.machine, Machine::X64);
        assert!(report.is_dll);
        assert_eq!(report.image_base, 0x1_8000_0000);
        assert_eq!(report.entry_rva, 0x1000);
        assert!(report.security.aslr && report.security.nx && report.security.high_entropy_va);
        assert!(!report.security.control_flow_guard);
        let names: Vec<_> = report.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [".text", ".idata", ".edata", ".rsrc"]);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);

        let dirs: Vec<_> = report
            .data_directories
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(dirs, ["export", "import", "resource", "delay_import"]);

        let imports = report.imports.present().unwrap();
        assert_eq!(imports.total_functions, 4);
        assert!(!imports.truncated);
        assert_eq!(imports.libraries[0].name, "KERNEL32.dll");
        assert_eq!(
            imports.libraries[0].functions[1],
            ImportedFunction::Name {
                name: "Sleep".into(),
                hint: 1
            }
        );
        assert_eq!(
            imports.libraries[1].functions,
            [ImportedFunction::Ordinal(1)]
        );
        assert!(imports.libraries[2].delay_load);
        assert_eq!(imports.libraries[2].name, "USER32.dll");

        let exports = report.exports.present().unwrap();
        assert_eq!(exports.dll_name.as_deref(), Some("sample.dll"));
        assert_eq!(exports.total, 3);
        let beta = exports
            .entries
            .iter()
            .find(|e| e.name.as_deref() == Some("Beta"))
            .unwrap();
        assert_eq!(beta.target, ExportTargetInfo::Address(0x1002));
        let gamma = exports
            .entries
            .iter()
            .find(|e| e.name.as_deref() == Some("Gamma"))
            .unwrap();
        assert_eq!(
            gamma.target,
            ExportTargetInfo::Forward("OTHER.Delta".into())
        );

        let version = report.version.present().unwrap();
        assert_eq!(version.file_version.unwrap().to_string(), "1.2.3.4");
        assert_eq!(version.string("ProductName"), Some("Sample"));
    }

    #[test]
    fn pe32_x86_reads_32_bit_thunks() {
        let report = inspect(&sample(PeFormat::Pe32, 0x014c)).unwrap();
        assert_eq!(report.format, PeFormat::Pe32);
        assert_eq!(report.machine, Machine::X86);
        assert_eq!(report.image_base, 0x1000_0000);
        assert!(!report.security.high_entropy_va);
        let imports = report.imports.present().unwrap();
        assert_eq!(imports.total_functions, 4);
        assert_eq!(
            imports.libraries[1].functions,
            [ImportedFunction::Ordinal(1)]
        );
    }

    #[test]
    fn other_architectures_are_named() {
        let arm64 = inspect(&sample(PeFormat::Pe32Plus, 0xaa64)).unwrap();
        assert_eq!(arm64.machine, Machine::Arm64);
        let arm = inspect(&sample(PeFormat::Pe32, 0x01c4)).unwrap();
        assert_eq!(arm.machine, Machine::Arm);
        let odd = inspect(&sample(PeFormat::Pe32Plus, 0x5064)).unwrap();
        assert_eq!(odd.machine, Machine::Other(0x5064));
        for raw in [0x014c, 0x8664, 0xaa64, 0x01c4, 0x5064] {
            assert_eq!(Machine::from_raw(raw).raw(), raw);
        }
    }

    #[test]
    fn image_without_sections_or_tables() {
        let bytes = PeBuilder::new(PeFormat::Pe32Plus, 0x8664)
            .no_sections()
            .build();
        let report = inspect(&bytes).unwrap();
        assert!(report.sections.is_empty());
        assert!(report.data_directories.is_empty());
        assert_eq!(report.imports, Part::Absent);
        assert_eq!(report.exports, Part::Absent);
        assert_eq!(report.version, Part::Absent);
        assert!(report.warnings.iter().any(|w| w.contains("no sections")));
        assert!(report.warnings.iter().any(|w| w.contains("entry point")));
    }

    #[test]
    fn not_pe_inputs() {
        assert_eq!(inspect(&[]), Err(PeError::Truncated { what: "DOS header" }));
        assert_eq!(
            inspect(b"\x7fELF\x02\x01\x01"),
            Err(PeError::NotPe("no MZ signature"))
        );
        let mut bytes = sample(PeFormat::Pe32Plus, 0x8664);
        let nt = read_u32(&bytes, 0x3c).unwrap() as usize;
        bytes[nt] = b'X';
        assert_eq!(
            inspect(&bytes),
            Err(PeError::NotPe("no PE signature at e_lfanew"))
        );
    }

    #[test]
    fn e_lfanew_past_the_end() {
        let mut bytes = sample(PeFormat::Pe32Plus, 0x8664);
        bytes[0x3c..0x40].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        assert_eq!(
            inspect(&bytes),
            Err(PeError::Truncated {
                what: "PE signature"
            })
        );
    }

    #[test]
    fn unsupported_optional_header() {
        let mut bytes = sample(PeFormat::Pe32Plus, 0x8664);
        let magic_at = read_u32(&bytes, 0x3c).unwrap() as usize + 24;
        bytes[magic_at..magic_at + 2].copy_from_slice(&0x107u16.to_le_bytes());
        assert_eq!(inspect(&bytes), Err(PeError::UnsupportedFormat(0x107)));
    }

    #[test]
    fn every_truncation_is_handled() {
        for format in [PeFormat::Pe32, PeFormat::Pe32Plus] {
            let full = sample(format, 0x8664);
            // The end of the section table: four sections after the optional header.
            let nt = read_u32(&full, 0x3c).unwrap() as usize;
            let optional_size = read_u16(&full, nt + 4 + 16).unwrap() as usize;
            let headers_end = nt + 4 + FILE_HEADER_SIZE + optional_size + 4 * SECTION_HEADER_SIZE;
            for len in 0..full.len() {
                let result = inspect(&full[..len]);
                if len < headers_end {
                    assert!(result.is_err(), "{len} bytes of headers parsed");
                }
                // Past the headers, sections are cut off: tables may be Malformed
                // and warnings appear, but nothing panics.
            }
        }
    }

    #[test]
    fn truncated_headers_name_the_part() {
        let full = sample(PeFormat::Pe32Plus, 0x8664);
        let nt = read_u32(&full, 0x3c).unwrap() as usize;
        assert_eq!(
            inspect(&full[..nt + 10]),
            Err(PeError::Truncated {
                what: "file header"
            })
        );
        assert_eq!(
            inspect(&full[..nt + 4 + 20 + 100]),
            Err(PeError::Truncated {
                what: "optional header"
            })
        );
    }

    #[test]
    fn cut_sections_are_warned_about_and_tables_malformed() {
        let full = sample(PeFormat::Pe32Plus, 0x8664);
        // Headers and .text survive; .idata onward is gone.
        let report = inspect(&full[..0x600]).unwrap();
        assert!(report.warnings.iter().any(|w| w.contains("past the end")));
        assert!(matches!(report.imports, Part::Malformed(_)));
        assert!(matches!(report.exports, Part::Malformed(_)));
    }

    #[test]
    fn broken_import_table_keeps_the_rest() {
        let mut bytes = sample(PeFormat::Pe32Plus, 0x8664);
        // Point the first descriptor's name far outside the image.
        let idata = 0x600;
        bytes[idata + 12..idata + 16].copy_from_slice(&0x7fff_0000u32.to_le_bytes());
        let report = inspect(&bytes).unwrap();
        assert!(matches!(report.imports, Part::Malformed(_)));
        assert!(report.exports.present().is_some());
        assert!(report.version.present().is_some());
    }

    #[test]
    fn limits_cap_lists() {
        let bytes = sample(PeFormat::Pe32Plus, 0x8664);
        let limits = Limits {
            max_imports: 2,
            max_exports: 1,
            ..Limits::default()
        };
        let report = inspect_with(&bytes, limits).unwrap();
        let imports = report.imports.present().unwrap();
        assert!(imports.truncated);
        assert_eq!(imports.total_functions, 4);
        let listed: usize = imports.libraries.iter().map(|l| l.functions.len()).sum();
        assert_eq!(listed, 2);
        let exports = report.exports.present().unwrap();
        assert!(exports.truncated);
        assert_eq!(exports.entries.len(), 1);
        assert_eq!(exports.total, 3);
    }

    #[test]
    fn report_round_trips_through_json() {
        let report = inspect(&sample(PeFormat::Pe32Plus, 0x8664)).unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"machine\":\"x64\""));
        assert!(json.contains("\"status\":\"present\""));
        let back: PeReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);
    }

    #[test]
    fn inspect_file_hashes_and_parses() {
        let dir = std::env::temp_dir().join(format!("nim-inspect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.dll");
        let bytes = sample(PeFormat::Pe32Plus, 0x8664);
        std::fs::write(&path, &bytes).unwrap();

        let file = inspect_file(&path, Limits::default()).unwrap();
        assert_eq!(file.size, bytes.len() as u64);
        assert_eq!(file.sha256, hash::sha256_bytes(&bytes));
        assert!(file.pe.is_ok());

        let small = Limits {
            max_file_bytes: 100,
            ..Limits::default()
        };
        match inspect_file(&path, small) {
            Err(InspectError::TooLarge { size, sha256, .. }) => {
                assert_eq!(size, bytes.len() as u64);
                assert_eq!(sha256, hash::sha256_bytes(&bytes));
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }

        let text = dir.join("notes.txt");
        std::fs::write(&text, b"hello").unwrap();
        let file = inspect_file(&text, Limits::default()).unwrap();
        assert_eq!(file.pe, Err(PeError::NotPe("no MZ signature")));

        assert!(matches!(
            inspect_file(&dir.join("missing.dll"), Limits::default()),
            Err(InspectError::Io { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
