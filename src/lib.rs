//! crowbot as a library for its binary and its tests. The binary is only `cli::run`.

pub mod agent;
pub mod api;
pub mod app;
pub mod auth;
pub mod battery;
pub mod cli;
pub mod commands;
pub mod config;
pub mod conversation;
pub mod data;
pub mod effort;
pub mod forums;
pub mod frontend;
pub mod io;
pub mod live;
pub mod mcp;
pub mod mode;
pub mod models;
pub mod permission;
pub mod release;
pub mod session;
pub mod snapshot;
#[cfg(test)]
pub mod testing;
pub mod text;
pub mod tools;
