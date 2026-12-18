mod cluster;
mod config;
mod credentials;
mod environment;
mod error;
mod i18n;
mod kubeconfig_import;
mod runner;
mod tools;
mod tui;

use crate::config::AppPaths;
use crate::i18n::{error_text, Lang};
use crate::runner::SystemRunner;

fn main() {
    if let Some(arg) = std::env::args_os().nth(1) {
        if arg == "-V" || arg == "--version" {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return;
        }
        if arg == "-h" || arg == "--help" {
            println!(
                "{} {} ({})\n\nUsage:\n  {} [OPTIONS]\n\nOptions:\n  -h, --help     Show this help message\n  -V, --version  Show version",
                config::APP_NAME,
                env!("CARGO_PKG_VERSION"),
                Lang::Zh.t().version,
                env!("CARGO_PKG_NAME"),
            );
            return;
        }
        eprintln!("Unknown argument: {} (try --help)", arg.to_string_lossy());
        std::process::exit(2);
    }

    let paths = match AppPaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("{}", error_text(&error, Lang::Zh));
            std::process::exit(1);
        }
    };
    let runner = SystemRunner;
    if let Err(error) = tui::run(&paths, &runner) {
        // TUI is already torn down here, so plain stderr is the right channel.
        eprintln!("{}", error_text(&error, Lang::Zh));
        std::process::exit(1);
    }
}
