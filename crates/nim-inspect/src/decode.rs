//! x86 and x86-64 instruction decoding with iced-x86.
//!
//! The input is a byte slice the caller chose, and an instruction pointer to label
//! it with. This module has no notion of PE files, sections, symbols or exports:
//! it decodes bytes, nothing more.

use iced_x86::{
    Decoder, DecoderError, DecoderOptions, FlowControl, Formatter, Instruction, IntelFormatter,
    OpKind, Register,
};
use serde::{Deserialize, Serialize};

/// The processor mode to decode for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bitness {
    B16,
    B32,
    B64,
}

impl Bitness {
    fn bits(self) -> u32 {
        match self {
            Self::B16 => 16,
            Self::B32 => 32,
            Self::B64 => 64,
        }
    }
}

/// One operand of a decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operand {
    /// Lowercase register name, such as `rax`.
    Register(String),
    /// An immediate, sign-extended to 64 bits where the instruction does so.
    Immediate(u64),
    /// `[segment: base + index * scale + displacement]`; registers lowercase,
    /// absent ones `None`. For RIP-relative operands the displacement is the
    /// target address.
    Memory {
        segment: Option<String>,
        base: Option<String>,
        index: Option<String>,
        scale: u32,
        displacement: u64,
    },
    /// The target of a relative jump or call.
    NearBranch(u64),
    /// A far jump or call target.
    FarBranch { selector: u16, offset: u32 },
    /// Any other operand kind, by iced-x86's name for it.
    Other(String),
}

/// How an instruction changes the flow of execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    Next,
    Branch,
    ConditionalBranch,
    IndirectBranch,
    Call,
    IndirectCall,
    Return,
    Interrupt,
    XbeginXabortXend,
    Exception,
}

impl From<FlowControl> for Flow {
    fn from(flow: FlowControl) -> Self {
        match flow {
            FlowControl::Next => Self::Next,
            FlowControl::UnconditionalBranch => Self::Branch,
            FlowControl::ConditionalBranch => Self::ConditionalBranch,
            FlowControl::IndirectBranch => Self::IndirectBranch,
            FlowControl::Call => Self::Call,
            FlowControl::IndirectCall => Self::IndirectCall,
            FlowControl::Return => Self::Return,
            FlowControl::Interrupt => Self::Interrupt,
            FlowControl::XbeginXabortXend => Self::XbeginXabortXend,
            FlowControl::Exception => Self::Exception,
        }
    }
}

/// A decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decoded {
    /// Where it starts in the input.
    pub offset: usize,
    /// Its address: the `ip` given plus `offset`.
    pub ip: u64,
    /// Its length in bytes (1 to 15).
    pub length: usize,
    /// Lowercase, such as `mov`.
    pub mnemonic: String,
    /// The whole instruction in Intel syntax, such as `mov rax,[rip+10h]`.
    pub text: String,
    pub operands: Vec<Operand>,
    pub flow: Flow,
    /// The address a RIP-relative memory operand refers to.
    pub ip_relative_target: Option<u64>,
}

/// Why no instruction was decoded at `offset`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecodeError {
    /// The byte at `offset` does not start a valid instruction. Decoding resumes
    /// at the next byte, so `length` is 1.
    #[error("invalid instruction at offset {offset} ({length} bytes)")]
    Invalid { offset: usize, length: usize },
    /// The input ends inside an instruction.
    #[error("incomplete instruction at offset {offset}: only {available} bytes left")]
    Incomplete { offset: usize, available: usize },
    /// There was nothing to decode.
    #[error("no bytes to decode")]
    Empty,
}

fn register(register: Register) -> Option<String> {
    (register != Register::None).then(|| format!("{register:?}").to_ascii_lowercase())
}

fn operands(instruction: &Instruction) -> Vec<Operand> {
    (0..instruction.op_count())
        .map(|i| match instruction.op_kind(i) {
            OpKind::Register => {
                Operand::Register(register(instruction.op_register(i)).unwrap_or_default())
            }
            OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => {
                Operand::NearBranch(instruction.near_branch_target())
            }
            OpKind::FarBranch16 => Operand::FarBranch {
                selector: instruction.far_branch_selector(),
                offset: u32::from(instruction.far_branch16()),
            },
            OpKind::FarBranch32 => Operand::FarBranch {
                selector: instruction.far_branch_selector(),
                offset: instruction.far_branch32(),
            },
            OpKind::Immediate8
            | OpKind::Immediate8_2nd
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => Operand::Immediate(instruction.immediate(i)),
            OpKind::Memory => Operand::Memory {
                segment: register(instruction.segment_prefix()),
                base: register(instruction.memory_base()),
                index: register(instruction.memory_index()),
                scale: instruction.memory_index_scale(),
                displacement: instruction.memory_displacement64(),
            },
            other => Operand::Other(format!("{other:?}")),
        })
        .collect()
}

fn describe(instruction: &Instruction, offset: usize, formatter: &mut IntelFormatter) -> Decoded {
    let mut text = String::new();
    formatter.format(instruction, &mut text);
    Decoded {
        offset,
        ip: instruction.ip(),
        length: instruction.len(),
        mnemonic: format!("{:?}", instruction.mnemonic()).to_ascii_lowercase(),
        text,
        operands: operands(instruction),
        flow: instruction.flow_control().into(),
        ip_relative_target: instruction
            .is_ip_rel_memory_operand()
            .then(|| instruction.ip_rel_memory_address()),
    }
}

/// Decodes the instruction at the start of `bytes`, labelled with address `ip`.
///
/// # Errors
///
/// [`DecodeError::Empty`] for no bytes, [`DecodeError::Incomplete`] when the bytes
/// end inside the instruction, [`DecodeError::Invalid`] when they are not one.
pub fn decode_one(bytes: &[u8], bitness: Bitness, ip: u64) -> Result<Decoded, DecodeError> {
    decode_all(bytes, bitness, ip)
        .next()
        .unwrap_or(Err(DecodeError::Empty))
}

/// Decodes `bytes` from the start, one instruction after another, labelled from
/// address `ip`. A byte that starts no valid instruction yields
/// [`DecodeError::Invalid`] and decoding goes on at the next byte; an incomplete one yields
/// [`DecodeError::Incomplete`] and ends the sequence. Empty input yields nothing.
pub fn decode_all(
    bytes: &[u8],
    bitness: Bitness,
    ip: u64,
) -> impl Iterator<Item = Result<Decoded, DecodeError>> + '_ {
    let mut decoder = Decoder::with_ip(bitness.bits(), bytes, ip, DecoderOptions::NONE);
    let mut formatter = IntelFormatter::new();
    let mut instruction = Instruction::default();
    let mut done = false;
    std::iter::from_fn(move || {
        if done || !decoder.can_decode() {
            return None;
        }
        let offset = decoder.position();
        decoder.decode_out(&mut instruction);
        match decoder.last_error() {
            DecoderError::None => Some(Ok(describe(&instruction, offset, &mut formatter))),
            DecoderError::NoMoreBytes => {
                done = true;
                Some(Err(DecodeError::Incomplete {
                    offset,
                    available: bytes.len() - offset,
                }))
            }
            // `InvalidInstruction`, and any kind a later iced-x86 adds. iced-x86 may
            // count bytes after the bad opcode into the invalid instruction; step
            // over one byte only, so a valid instruction right after it is found.
            _ => {
                if offset + 1 >= bytes.len() || decoder.set_position(offset + 1).is_err() {
                    done = true;
                } else {
                    // The position and the address are separate in iced-x86.
                    decoder.set_ip(ip.wrapping_add(offset as u64 + 1));
                }
                let length = 1;
                Some(Err(DecodeError::Invalid { offset, length }))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one64(bytes: &[u8]) -> Decoded {
        decode_one(bytes, Bitness::B64, 0x1000).unwrap()
    }

    #[test]
    fn simple_instructions() {
        let ret = one64(&[0xc3]);
        assert_eq!(
            (ret.mnemonic.as_str(), ret.length, ret.flow),
            ("ret", 1, Flow::Return)
        );

        let xor = one64(&[0x48, 0x31, 0xc0]);
        assert_eq!(xor.mnemonic, "xor");
        assert_eq!(xor.text, "xor rax,rax");
        assert_eq!(
            xor.operands,
            [
                Operand::Register("rax".into()),
                Operand::Register("rax".into())
            ]
        );
    }

    #[test]
    fn relative_call_target() {
        // call +0x10 from 0x1000: target = 0x1000 + 5 + 0x10.
        let call = one64(&[0xe8, 0x10, 0, 0, 0]);
        assert_eq!(call.flow, Flow::Call);
        assert_eq!(call.operands, [Operand::NearBranch(0x1015)]);
    }

    #[test]
    fn rip_relative_memory() {
        // mov rax,[rip+0x10]
        let mov = one64(&[0x48, 0x8b, 0x05, 0x10, 0, 0, 0]);
        assert_eq!(mov.length, 7);
        assert_eq!(mov.ip_relative_target, Some(0x1000 + 7 + 0x10));
        match &mov.operands[1] {
            Operand::Memory {
                base, displacement, ..
            } => {
                assert_eq!(base.as_deref(), Some("rip"));
                assert_eq!(*displacement, 0x1017);
            }
            other => panic!("expected memory, got {other:?}"),
        }
    }

    #[test]
    fn immediates_and_memory_with_index() {
        // mov dword [rbx+rcx*4+8],0x2a
        let mov = one64(&[0xc7, 0x44, 0x8b, 0x08, 0x2a, 0, 0, 0]);
        assert_eq!(
            mov.operands,
            [
                Operand::Memory {
                    segment: None,
                    base: Some("rbx".into()),
                    index: Some("rcx".into()),
                    scale: 4,
                    displacement: 8,
                },
                Operand::Immediate(0x2a),
            ]
        );
    }

    #[test]
    fn multi_byte_nop() {
        let nop = one64(&[0x0f, 0x1f, 0x44, 0x00, 0x00]);
        assert_eq!((nop.mnemonic.as_str(), nop.length), ("nop", 5));
    }

    #[test]
    fn bitness_changes_meaning() {
        // 0x48 is `dec eax` in 32-bit code and a REX.W prefix in 64-bit code.
        let in32 = decode_one(&[0x48], Bitness::B32, 0).unwrap();
        assert_eq!(in32.mnemonic, "dec");
        assert_eq!(
            decode_one(&[0x48], Bitness::B64, 0),
            Err(DecodeError::Incomplete {
                offset: 0,
                available: 1
            })
        );
    }

    #[test]
    fn invalid_instruction() {
        // `push es` does not exist in 64-bit mode.
        assert_eq!(
            decode_one(&[0x06, 0x90], Bitness::B64, 0),
            Err(DecodeError::Invalid {
                offset: 0,
                length: 1
            })
        );
        let ud2 = one64(&[0x0f, 0x0b]);
        assert_eq!((ud2.mnemonic.as_str(), ud2.flow), ("ud2", Flow::Exception));
    }

    #[test]
    fn incomplete_and_empty() {
        assert_eq!(
            decode_one(&[0x48, 0x8b], Bitness::B64, 0),
            Err(DecodeError::Incomplete {
                offset: 0,
                available: 2
            })
        );
        assert_eq!(decode_one(&[], Bitness::B64, 0), Err(DecodeError::Empty));
        assert_eq!(decode_all(&[], Bitness::B64, 0).count(), 0);
    }

    #[test]
    fn sequence_continues_past_invalid_and_stops_when_incomplete() {
        let bytes = [0x90, 0x06, 0xc3, 0x48, 0x8b];
        let results: Vec<_> = decode_all(&bytes, Bitness::B64, 0x400).collect();
        assert_eq!(results.len(), 4, "{results:?}");
        assert_eq!(results[0].as_ref().unwrap().mnemonic, "nop");
        assert!(matches!(
            results[1],
            Err(DecodeError::Invalid { offset: 1, .. })
        ));
        let ret = results[2].as_ref().unwrap();
        assert_eq!(
            (ret.mnemonic.as_str(), ret.offset, ret.ip),
            ("ret", 2, 0x402)
        );
        assert_eq!(
            results[3],
            Err(DecodeError::Incomplete {
                offset: 3,
                available: 2
            })
        );
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut state = 0x2545_f491u32;
        let bytes: Vec<u8> = (0..4096)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        for bitness in [Bitness::B16, Bitness::B32, Bitness::B64] {
            let consumed: usize = decode_all(&bytes, bitness, 0)
                .map(|r| match r {
                    Ok(d) => d.length,
                    Err(DecodeError::Invalid { length, .. }) => length,
                    Err(DecodeError::Incomplete { available, .. }) => available,
                    Err(DecodeError::Empty) => 0,
                })
                .sum();
            assert_eq!(consumed, bytes.len());
        }
    }

    #[test]
    fn serializes() {
        let json = serde_json::to_string(&one64(&[0xc3])).unwrap();
        assert!(json.contains("\"mnemonic\":\"ret\""));
        assert!(json.contains("\"flow\":\"return\""));
    }
}
