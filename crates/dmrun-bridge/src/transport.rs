//! Minimal outbound transport abstraction shared by the CLI gateway adapter
//! (`server/src/bridge.rs`) and the embedded `loopback` server.

use std::fs::File;
use std::path::PathBuf;
use std::sync::mpsc::{SendError, Sender};
use std::sync::Arc;

/// Sentinel payload requesting clean WebSocket close.
pub const CLOSE: &str = "\u{0}close";

/// Negotiated view wire compression capabilities for a browser client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeWireCaps {
    pub compact_views: bool,
    pub layer_cache: bool,
    pub order_runs: bool,
    pub pose_deltas: bool,
}

/// Abstract outbound sink for a bridge WebSocket session.
pub trait BridgeSink: Send + Sync + 'static {
    fn send(&self, msg: String) -> Result<(), SendError<String>>;

    fn wire_caps(&self) -> BridgeWireCaps {
        BridgeWireCaps::default()
    }

    fn waiting_for_full(&self) -> bool {
        false
    }

    fn take_needs_full_resync(&self) -> bool {
        false
    }

    /// Wake any HTTP `/cache/` requests awaiting newly downloaded browser resources.
    fn notify_cache(&self) {}
}

/// Cheaply cloneable outbound bridge channel handle.
#[derive(Clone)]
pub struct BridgeOut(Arc<dyn BridgeSink>);

impl BridgeOut {
    pub fn new(sink: impl BridgeSink) -> Self {
        Self(Arc::new(sink))
    }

    pub fn from_channel(tx: Sender<String>) -> Self {
        struct ChannelSink(Sender<String>);
        impl BridgeSink for ChannelSink {
            fn send(&self, msg: String) -> Result<(), SendError<String>> {
                self.0.send(msg)
            }
        }
        Self::new(ChannelSink(tx))
    }

    #[inline]
    pub fn send(&self, msg: String) -> Result<(), SendError<String>> {
        self.0.send(msg)
    }

    #[inline]
    pub fn wire_caps(&self) -> BridgeWireCaps {
        self.0.wire_caps()
    }

    #[inline]
    pub fn compact_views(&self) -> bool {
        self.0.wire_caps().compact_views
    }

    #[inline]
    pub fn layer_cache(&self) -> bool {
        self.0.wire_caps().layer_cache
    }

    #[inline]
    pub fn order_runs(&self) -> bool {
        self.0.wire_caps().order_runs
    }

    #[inline]
    pub fn pose_deltas(&self) -> bool {
        self.0.wire_caps().pose_deltas
    }

    #[inline]
    pub fn waiting_for_full(&self) -> bool {
        self.0.waiting_for_full()
    }

    #[inline]
    pub fn take_needs_full_resync(&self) -> bool {
        self.0.take_needs_full_resync()
    }

    #[inline]
    pub fn notify_cache(&self) {
        self.0.notify_cache();
    }
}

/// Result of opening a scoped session cache entry (`/cache/<scope>/<alias>`).
pub enum BridgeCacheEntry {
    File(File),
    Icon(PathBuf),
    Unpublished,
}
