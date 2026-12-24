#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod agent;
#[cfg(any(target_os = "linux", test))]
mod cmdline;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "macos")]
#[path = "desktop_unavailable.rs"]
mod desktop;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod egress;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod execute;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod files;
#[cfg(any(target_os = "linux", test))]
mod hosts;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod image_env;
#[cfg(target_os = "linux")]
mod init;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod shell;
#[cfg(any(target_os = "linux", test))]
mod shutdown;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tunnel;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    if image_env::maybe_run_cli()? {
        return Ok(());
    }
    init::maybe_bootstrap_pid1()?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(linux::run())
}

#[cfg(target_os = "macos")]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    macos::run().await
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("kumoba-guest runs inside a Linux or macOS sandbox");
    std::process::exit(1);
}
