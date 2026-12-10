//! Krino Relay: run agent CLIs on another machine.
//!
//! Main Krino initiates every connection outbound to a `krino-relay`
//! host (zero inbound ports on main, the OpenCode-server posture).
//! The relay verifies a Bearer `krino_relay_...` key on every
//! request and spawns the leased child with exactly the argv/env/
//! flags main computed. The relay MCP proxy is explicitly OUT of
//! this slice (see `client.rs`): the first cut is zero-MCP, the
//! opencode-server shape — system prompt + mission in, final text +
//! diff out.
//!
//! Remaining by design, not by accident: a TLS listener (or an
//! operator-provided tunnel) for remote relays, the relay MCP proxy,
//! Marketplace distribution of the relay binary, and multi-user
//! scoping. See `protocol.rs` for the honest TLS limit.
pub mod client;
pub mod leases;
pub mod machines;
pub mod protocol;
pub mod server;


