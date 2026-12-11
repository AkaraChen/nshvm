pub mod cli;
pub mod paths;
pub mod release;
pub mod version;

pub type Result<T> = std::result::Result<T, String>;
