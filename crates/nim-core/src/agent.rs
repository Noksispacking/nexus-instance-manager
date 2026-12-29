//! What `nexus-instance-manager-agent`, running in an instance's session, and the service say to
//! each other on the agent's pipe. Framed like the service protocol
//! (`protocol::write_message`). The agent speaks first, and the service answers
//! every message with [`ToAgent::Pace`], so one thread on each side suffices.

use serde::{Deserialize, Serialize};

/// The pipe the service makes for one start of an instance's agent; `start` tells
/// starts apart, so a late agent never reaches a newer one's pipe.
pub fn pipe_name(instance: &str, start: u64) -> String {
    format!(r"\\.\pipe\nim-agent-{instance}-{start}")
}

/// How long the agent waits for a new picture before it asks again how often it
/// should look (so a change of pace reaches it soon).
pub const IDLE_ASK_MS: u32 = 250;

/// From the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromAgent {
    /// Pictures are drawn into these textures from now on: one NT handle per slot,
    /// valid in the agent's process. Sent first, and again after a size change.
    Screen {
        width: u32,
        height: u32,
        /// The GPU they are on (its LUID: high part, low part).
        adapter: (i32, u32),
        handles: Vec<u64>,
    },
    /// A finished picture is in `slot` of the last `Screen`; drawing it took
    /// `capture_us` (0 from an agent that does not say).
    Presented {
        slot: u32,
        #[serde(default)]
        capture_us: u64,
    },
    /// Nothing new; asks how often to look. What the looks since the last picture
    /// found, for the log should the agent be stuck (0 from one that does not say):
    /// `timeouts` nothing at all, `pointer_only` only the pointer moved, `restarts`
    /// the capture was lost and made again.
    Idle {
        #[serde(default)]
        timeouts: u32,
        #[serde(default)]
        pointer_only: u32,
        #[serde(default)]
        restarts: u32,
    },
    /// The screen cannot be captured now (the agent keeps trying): the last
    /// `Screen` gets no more pictures.
    Unavailable { reason: String },
}

/// From the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToAgent {
    /// At most one picture every `interval_ms`; 0: none for now (nothing shows the
    /// screen).
    Pace { interval_ms: u64 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_message, write_message};

    #[test]
    fn messages_round_trip() {
        let screen = FromAgent::Screen {
            width: 1920,
            height: 1080,
            adapter: (-1, 0xABCD),
            handles: vec![0x10, 0x14, 0x18, 0x1C],
        };
        let mut buffer = Vec::new();
        write_message(&mut buffer, &screen).unwrap();
        write_message(&mut buffer, &ToAgent::Pace { interval_ms: 33 }).unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(read_message::<_, FromAgent>(&mut reader).unwrap(), screen);
        assert_eq!(
            read_message::<_, ToAgent>(&mut reader).unwrap(),
            ToAgent::Pace { interval_ms: 33 }
        );
    }

    #[test]
    fn an_idle_message_may_leave_out_what_it_found() {
        assert_eq!(
            serde_json::from_str::<FromAgent>(r#"{"type":"idle"}"#).unwrap(),
            FromAgent::Idle {
                timeouts: 0,
                pointer_only: 0,
                restarts: 0
            }
        );
    }

    #[test]
    fn pipe_names_differ_by_start() {
        assert_ne!(pipe_name("a", 1), pipe_name("a", 2));
        assert!(pipe_name("demo-2", 7).starts_with(r"\\.\pipe\nim-agent-demo-2-"));
    }
}
