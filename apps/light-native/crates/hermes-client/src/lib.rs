//! Everything of Hermes Light that is not user interface: connecting and signing in to a remote
//! gateway, its chats and turns, and turning their events into rows.
//!
//! [`client::Client`] is the connection, `api` adds the typed calls to it, [`transcript`] is pure.
#![deny(unsafe_code)]

pub mod api;
pub mod auth;
pub mod client;
mod cursor;
pub mod endpoint;
pub mod error;
mod http;
pub mod model;
mod rpc;
pub mod store;
pub mod transcript;
mod wire;

pub use auth::{Credential, Probe, Provider};
pub use client::{Client, ClientEvent, ConnState};
pub use endpoint::Endpoint;
pub use error::{Error, Result};
pub use store::{Connection, Store};
