//! discosnoop as a library, so integration tests can drive the router and the registry
//! without going through the binary (and without a Discord token).

pub mod api;
pub mod audio;
pub mod bot;
pub mod cli;
pub mod registry;
pub mod web;
