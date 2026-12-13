mod compose;
mod exec;
mod forge;
mod git;
mod inventory;
mod rollout;
mod state;
mod status;
mod sync;

use std::{path::Path, process::ExitCode};

type Result<T> = std::result::Result<T, String>;

const HELP: &str = "\
srvctl status [--json]     Show the checkout, open problems and every project
srvctl retry PROJECT       Roll a project out now from the checkout
srvctl check [--repo DIR]  Validate srvctl.yml and its projects at committed HEAD
srvctl sync                Run one poll, as srvctl.service does

The checkout is $SRVCTL_DIRECTORY, or /srv.";

fn check(dir: &Path) -> Result<bool> {
    let repo = git::Repo::open(dir)?;
    let head = repo.resolve("HEAD")?;
    let errors = inventory::check(&repo, &head);
    for error in &errors {
        eprintln!("srvctl: {error}");
    }
    if errors.is_empty() {
        println!("srvctl.yml and its projects are valid at {head}");
    }
    Ok(errors.is_empty())
}

/// `Ok(false)` is a completed run with a finding: an invalid repository, or a
/// poll with a new problem.
fn run() -> Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let config = sync::Config::from_env();
    match args[..] {
        ["status"] => status::status(&config, false).map(|()| true),
        ["status", "--json"] => status::status(&config, true).map(|()| true),
        ["retry", name] if !name.starts_with('-') => sync::retry(&config, name).map(|()| true),
        ["sync"] => sync::sync(&config),
        ["check"] => check(Path::new(".")),
        ["check", "--repo", dir] => check(Path::new(dir)),
        ["--version"] => {
            println!("srvctl {}", env!("CARGO_PKG_VERSION"));
            Ok(true)
        }
        [] | ["--help" | "-h" | "help"] => {
            println!("{HELP}");
            Ok(true)
        }
        _ => Err(format!("unknown command\n{HELP}")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("srvctl: {error}");
            ExitCode::FAILURE
        }
    }
}
