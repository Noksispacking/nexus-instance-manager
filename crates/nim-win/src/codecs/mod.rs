//! What this PC offers for video: its GPUs and the Media Foundation decoders and
//! encoders Windows has for each codec. [`probe`] is the `nexus-instance-manager-service
//! video-backends` report. NIM decodes with Media Foundation (`video`,
//! `gpu_video`); it has no encoder of its own.

pub mod mf;

use std::fmt;

use crate::adapters::{self, Adapter};

/// The codecs the report covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodecKind {
    H264,
    Hevc,
    Av1,
}

impl CodecKind {
    pub const ALL: [Self; 3] = [Self::H264, Self::Hevc, Self::Av1];

    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// A codec's Media Foundation decoders and encoders.
pub type MfCodec = (
    CodecKind,
    Result<Vec<mf::Transform>, String>,
    Result<Vec<mf::Transform>, String>,
);

#[derive(Debug, Clone)]
pub struct Report {
    pub adapters: Vec<Adapter>,
    /// Media Foundation transforms per codec: (codec, decoders, encoders).
    pub media_foundation: Vec<MfCodec>,
}

/// Looks at every GPU and Media Foundation transform on this PC.
pub fn probe() -> Report {
    Report {
        adapters: adapters::list().unwrap_or_default(),
        media_foundation: CodecKind::ALL
            .into_iter()
            .map(|codec| {
                (
                    codec,
                    mf::transforms(codec, false),
                    mf::transforms(codec, true),
                )
            })
            .collect(),
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let adapter_name = |luid: u64| {
            self.adapters
                .iter()
                .find(|a| a.luid == luid)
                .map_or_else(|| format!("GPU {luid:016X}"), |a| a.name.clone())
        };
        writeln!(f, "GPUs")?;
        for a in &self.adapters {
            let kind = if a.software { ", software" } else { "" };
            let driver = a.driver.as_deref().unwrap_or("unknown");
            writeln!(
                f,
                "  {} ({}{kind}), driver {driver}, LUID {:016X}",
                a.name, a.vendor, a.luid
            )?;
        }

        writeln!(f, "\nMedia Foundation")?;
        for (codec, decoders, encoders) in &self.media_foundation {
            for (what, list) in [("decoders", decoders), ("encoders", encoders)] {
                write!(f, "  {} {what}: ", codec.name())?;
                match list {
                    Ok(list) if list.is_empty() => writeln!(f, "none")?,
                    Ok(list) => {
                        let names: Vec<String> = list
                            .iter()
                            .map(|t| match (t.hardware_vendor.as_deref(), t.adapter_luid) {
                                (Some(_), Some(luid)) => {
                                    format!("{} [hardware, {}]", t.name, adapter_name(luid))
                                }
                                (Some(_), None) => format!("{} [hardware]", t.name),
                                _ => t.name.clone(),
                            })
                            .collect();
                        writeln!(f, "{}", names.join("; "))?;
                    }
                    Err(e) => writeln!(f, "{e}")?,
                }
            }
        }
        Ok(())
    }
}
