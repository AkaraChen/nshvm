pub mod alias;
pub mod cli;
pub mod config;
pub mod net;
pub mod paths;
pub mod release;
pub mod self_update;
pub mod shell;
pub mod version;

pub type Result<T> = std::result::Result<T, String>;
