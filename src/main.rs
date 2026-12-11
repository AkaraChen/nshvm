use std::env;
use std::process;

use clap::Parser;

use nshvm::cli::{execute, Cli};
use nshvm::paths::Paths;
use nshvm::release::ReleaseSource;

fn main() {
    let cli = Cli::parse();
    let result = (|| -> Result<String, String> {
        let paths = Paths::from_env()?;
        let source = ReleaseSource::from_env();
        let cwd = env::current_dir().map_err(|e| format!("failed to get cwd: {e}"))?;
        let env_version = env::var("NSH_VERSION").ok();
        execute(cli.command, &paths, &source, &cwd, env_version.as_deref())
    })();

    match result {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(1);
        }
    }
}
