//! Krino Relay: run agent CLIs on another machine.
//!
//! Main Krino initiates every connection outbound to a `krino-relay`
//! host (zero inbound ports on main, the OpenCode-server posture).
//! The relay verifies a Bearer `krino_relay_...` key on every
//! request and spawns the leased child with exactly the argv/env/
//! flags main computed. Collaborative runs also get a short-lived,
//! loopback-only MCP listener on the worker. The desk retrieves
//! requests and returns results over this same outbound channel.
pub mod client;
pub mod leases;
pub mod machines;
pub mod protocol;
pub mod server;


