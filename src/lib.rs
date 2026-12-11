pub mod cli;
pub mod paths;
pub mod release;
pub mod self_update;
pub mod version;

pub type Result<T> = std::result::Result<T, String>;
