use std::env;
use std::process;

use anyhow::Context;
use clap::Parser;

use nshvm::cli::{execute, Cli};
use nshvm::config::Config;
use nshvm::net::NetworkConfig;
use nshvm::paths::Paths;
use nshvm::release::ReleaseSource;

fn run() -> nshvm::Result<String> {
    let cli = Cli::parse();
    let paths = Paths::from_env()?;
    let config = Config::load(&paths.config_file())?;
    let net = NetworkConfig::from_env_and_cli(cli.token.as_deref(), cli.proxy.as_deref(), &config);
    let source = ReleaseSource::from_env_with_network(net);
    let cwd = env::current_dir().context("failed to get cwd")?;
    let env_version = env::var("NSH_VERSION").ok();
    execute(cli.command, &paths, &source, &cwd, env_version.as_deref())
}

fn main() {
    match run() {
        Ok(output) if !output.is_empty() => println!("{output}"),
        Ok(_) => {}
        Err(err) => {
            eprintln!("error: {err:#}");
            process::exit(1);
        }
    }
}
