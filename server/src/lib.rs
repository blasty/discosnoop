//! discosnoop as a library, so integration tests can drive the router and the registry
//! without going through the binary (and without a Discord token).

// musl's default allocator serializes multithreaded allocation on one lock — a real
// regression for a workload that is all tokio tasks, per-listener broadcast buffers and
// a 50 Hz encode loop. Swap in mimalloc, but ONLY for the static musl artifacts: glibc,
// macOS and every dev/test build keep the system allocator, byte for byte. Defined in
// the lib so the binary inherits it.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod api;
pub mod audio;
pub mod bot;
pub mod cli;
pub mod registry;
pub mod web;
