pub mod alias;
pub mod archive;
pub mod cli;
pub mod config;
pub mod net;
pub mod paths;
pub mod release;
pub mod self_update;
pub mod shell;
pub mod sysproxy;
pub mod version;

pub type Result<T> = anyhow::Result<T>;
