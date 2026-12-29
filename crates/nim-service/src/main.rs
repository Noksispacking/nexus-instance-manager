#[cfg(windows)]
mod agents;
#[cfg(windows)]
mod cli;
#[cfg(windows)]
mod clients;
#[cfg(windows)]
mod diagnostics;
#[cfg(windows)]
mod dispatch;
#[cfg(windows)]
mod frames;
#[cfg_attr(not(windows), allow(dead_code))]
mod freeze;
#[cfg(windows)]
mod history;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod host_before;
#[cfg(windows)]
mod http;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod instances;
#[cfg(windows)]
mod keys;
#[cfg(windows)]
mod moved;
#[cfg(windows)]
mod output;
#[cfg(windows)]
mod performance;
#[cfg(windows)]
mod platform;
#[cfg(all(windows, feature = "tracy"))]
mod profiling;
#[cfg(windows)]
mod recovery;
#[cfg(windows)]
mod resources;
#[cfg(windows)]
mod restore_point;
#[cfg(windows)]
mod roblox;
#[cfg(windows)]
mod room;
#[cfg(windows)]
mod serve;
#[cfg_attr(not(windows), allow(dead_code))]
mod stuck;
#[cfg_attr(not(windows), allow(dead_code))]
mod tap;
#[cfg(windows)]
mod teardown;
#[cfg(windows)]
mod tuning;
#[cfg(windows)]
mod uninstall;
#[cfg(windows)]
mod update;
#[cfg(windows)]
mod users;
#[cfg(windows)]
mod watch;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    cli::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("nexus-instance-manager-service runs on Windows only");
    std::process::ExitCode::FAILURE
}
