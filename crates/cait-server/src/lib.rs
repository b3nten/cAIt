//! Configuration, process lifecycle, authenticated local transport and sessions.
mod approval;
mod bash;
mod context;
mod host;
mod registry;
mod review;
mod sessions;
mod skills;
mod status;
mod store;
mod title;
mod transport;
mod workspace;
pub use transport::Listener;
pub mod config;
pub mod error;
pub mod pidfile;
pub mod prompt;
pub mod server;

pub use config::Config;
pub use error::{Result, ServerError};
pub use pidfile::PidFile;
pub use server::Server;
