//! Peer collaboration and host-routed app tools extracted from `octos-agent`.

use octos_agent::tools::{ConcurrencyClass, Tool, ToolResult};

mod peer_checkpoint_inbox;

pub use peer_checkpoint_inbox::PeerCheckpointInboxTool;
