//! Peer collaboration and host-routed app tools extracted from `octos-agent`.

use octos_agent::tools::{ConcurrencyClass, Tool, ToolContext, ToolResult};

mod peer_checkpoint_inbox;
pub mod peer_close;
pub mod peer_fork;
pub mod peer_gather;
pub mod peer_handoff;
pub mod peer_list;
mod peer_publish;
pub mod peer_reopen;
pub mod peer_respond;
pub mod peer_send_input;

pub use peer_checkpoint_inbox::PeerCheckpointInboxTool;
pub use peer_close::{PeerCloseCallback, PeerCloseTool};
pub use peer_fork::PeerForkTool;
pub use peer_gather::{PeerGatherCallback, PeerGatherTool};
pub use peer_handoff::{
    PeerHandoffCallback, PeerHandoffRequest, PeerHandoffStaged, PeerHandoffTool,
};
pub use peer_list::{PeerListCallback, PeerListTool};
pub use peer_publish::PeerPublishTool;
pub use peer_reopen::PeerReopenTool;
pub use peer_respond::{
    PeerRespondAnswer, PeerRespondCallback, PeerRespondRequest, PeerRespondTool,
};
pub use peer_send_input::{
    PeerSendInputAnswerCallback, PeerSendInputCallback, PeerSendInputDelivery,
    PeerSendInputRefusal, PeerSendInputRequest, PeerSendInputTool,
};
