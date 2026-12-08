//! The control-plane protocol between the coordinator and its workers (plan.md §4, "Control
//! protocol"). Messages are NDJSON objects, one per line, each carrying `"v": PROTOCOL_VERSION`.
//!
//! The message types arrive with the worker (E3). Until then this crate holds only the version
//! constant, which both sides compare in `hello` and which the mismatch check (E8) treats as blocking.

/// Version of the coordinator–worker protocol. Bump it on any incompatible change to a message.
pub const PROTOCOL_VERSION: u32 = 1;
