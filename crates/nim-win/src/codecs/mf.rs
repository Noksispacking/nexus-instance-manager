//! Media Foundation's video encoders and decoders (transforms), the backend every
//! Windows PC has: vendors' hardware transforms (NVIDIA, AMD, Intel) and
//! Microsoft's own, which use the GPU through DXVA or run on the CPU.

use std::ptr;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFMediaType_Video, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO,
    MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, PWSTR};

use super::CodecKind;

/// One Media Foundation transform.
#[derive(Debug, Clone)]
pub struct Transform {
    pub name: String,
    /// `VEN_10DE` and the like for a vendor's hardware transform; `None` for
    /// Microsoft's software transforms (which may still use the GPU through DXVA).
    pub hardware_vendor: Option<String>,
    /// The GPU a hardware transform runs on, as DXGI's LUID packed in a `u64`.
    pub adapter_luid: Option<u64>,
}

fn subtype(codec: CodecKind) -> GUID {
    match codec {
        CodecKind::H264 => MFVideoFormat_H264,
        CodecKind::Hevc => MFVideoFormat_HEVC,
        CodecKind::Av1 => MFVideoFormat_AV1,
    }
}

unsafe fn string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut length = 0;
    unsafe {
        activate
            .GetAllocatedString(key, &mut value, &mut length)
            .ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as _));
        text
    }
}

/// The transforms that encode (`encoder`) or decode `codec`, best first.
///
/// # Errors
///
/// When Media Foundation cannot be started or asked for its transforms.
pub fn transforms(codec: CodecKind, encoder: bool) -> Result<Vec<Transform>, String> {
    let kind = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let _runtime = crate::media_foundation::Runtime::start()?;
    unsafe {
        let (category, input, output) = if encoder {
            (MFT_CATEGORY_VIDEO_ENCODER, None, Some(&raw const kind))
        } else {
            (MFT_CATEGORY_VIDEO_DECODER, Some(&raw const kind), None)
        };
        let (mut list, mut count) = (ptr::null_mut::<Option<IMFActivate>>(), 0u32);
        let found = windows::Win32::Media::MediaFoundation::MFTEnumEx(
            category,
            MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER,
            input,
            output,
            &mut list,
            &mut count,
        );
        let mut transforms = Vec::new();
        if found.is_ok() && !list.is_null() {
            // `count` activation objects, each owned by us.
            for slot in std::slice::from_raw_parts_mut(list, count as usize) {
                if let Some(activate) = slot.take() {
                    transforms.push(Transform {
                        name: string(&activate, &MFT_FRIENDLY_NAME_Attribute)
                            .unwrap_or_else(|| "(unnamed)".into()),
                        hardware_vendor: string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
                        adapter_luid: activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok(),
                    });
                }
            }
            CoTaskMemFree(Some(list as _));
        }
        found.map_err(|e| format!("cannot list Media Foundation transforms: {e}"))?;
        Ok(transforms)
    }
}
