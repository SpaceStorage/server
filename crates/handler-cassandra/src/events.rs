//! Server-pushed `EVENT` notifications.
//!
//! Clients subscribe with `REGISTER` and then receive `EVENT` frames on stream
//! `-1` when topology, node status or the schema changes. The event bus is a
//! broadcast channel so every connection sees every notification independently.

use std::net::IpAddr;

use crate::exec::SchemaChange;

/// A notification ready to be encoded as an `EVENT` frame.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    Topology {
        change: TopologyChange,
        address: IpAddr,
    },
    Status {
        change: StatusChange,
        address: IpAddr,
    },
    Schema(SchemaChange),
}

impl ServerEvent {
    /// The `REGISTER` event type this notification belongs to.
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::Topology { .. } => "TOPOLOGY_CHANGE",
            Self::Status { .. } => "STATUS_CHANGE",
            Self::Schema(_) => "SCHEMA_CHANGE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopologyChange {
    NewNode,
    RemovedNode,
}

impl TopologyChange {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NewNode => "NEW_NODE",
            Self::RemovedNode => "REMOVED_NODE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChange {
    Up,
    Down,
}

impl StatusChange {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "UP",
            Self::Down => "DOWN",
        }
    }
}
