#[cfg(verus_keep_ghost)]
use vstd::prelude::*;
#[path = "kumoba-worker/confinement.rs"]
mod confinement;
#[path = "kumoba-worker/krun.rs"]
mod krun;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/legacy.rs"]
mod legacy;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/macos_clipboard.rs"]
mod macos_clipboard;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/macos_compact.rs"]
mod macos_compact;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/macos_image.rs"]
mod macos_image;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/macos_screen.rs"]
mod macos_screen;
#[cfg(target_os = "macos")]
#[path = "kumoba-worker/macos_unpack.rs"]
mod macos_unpack;
#[path = "kumoba-worker/vmm.rs"]
mod vmm;
use kumoba::{SANDBOX_MEMORY_MIB, SANDBOX_VCPUS};
use kumoba_protocol::{VERSION, WorkerConfig};
use libloading::Library;
use std::io::{BufRead, Read, Write};

type Failure = Box<dyn std::error::Error>;

fn main() {
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some("macos-image") {
        if let Err(error) = macos_image::main(std::env::args().skip(2).collect()) {
            eprintln!("kumoba-worker: {error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "macos")]
    if let Some(command) = std::env::args()
        .nth(1)
        .filter(|command| ["unpack-image", "sparsify-image"].contains(&command.as_str()))
    {
        let args = std::env::args().skip(2).collect();
        let result = if command == "unpack-image" {
            macos_unpack::unpack_main(args)
        } else {
            macos_unpack::sparsify_main(args)
        };
        if let Err(error) = result {
            eprintln!("kumoba-worker: {error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some("screen-check") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        if let Err(error) = macos_screen::check(&args) {
            eprintln!("kumoba-worker: {error}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = run() {
        eprintln!("kumoba-worker: {error}");
        if cfg!(target_os = "macos") {
            eprintln!(
                "kumoba-worker: on macOS this binary needs the com.apple.security.hypervisor and com.apple.security.virtualization entitlements; sign it as described at https://kumoba.dev/install"
            );
        }
        std::process::exit(125);
    }
}

fn serve(command: impl Fn(&str) -> Result<(), String>) -> ! {
    let mut lines = std::io::stdin().lock().lines();
    let mut stdout = std::io::stdout().lock();
    loop {
        match lines.next() {
            Some(Ok(line)) => {
                let reply = match command(line.trim()) {
                    Ok(()) => "ok".to_string(),
                    Err(error) => format!("error {error}"),
                };
                if writeln!(stdout, "{reply}")
                    .and_then(|()| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
            Some(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            ended => {
                eprintln!("owner pipe ended: {ended:?}");
                break;
            }
        }
    }
    std::process::exit(125);
}

fn run() -> Result<(), Failure> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(64 * 1024)
        .read_line(&mut line)?;
    let prepared = line.strip_prefix(kumoba_protocol::PREPARE_RESTORE);
    let config: WorkerConfig = serde_json::from_str(prepared.unwrap_or(&line))?;
    if prepared.is_some() != config.restore.is_some()
        || config.version != VERSION
        || !SANDBOX_VCPUS.contains(&config.vcpus)
        || !SANDBOX_MEMORY_MIB.contains(&config.memory_mib)
        || config.lock_fd < 3
    {
        return Err("invalid worker configuration".into());
    }
    if let Some(directory) = &config.machine {
        #[cfg(target_os = "macos")]
        return macos::run(&config, directory);
        #[cfg(not(target_os = "macos"))]
        return Err(format!("{} needs a macOS host", directory.display()).into());
    }
    if std::env::var("KUMOBAD_VMM").as_deref() == Ok("kumoba") {
        return vmm::run(&config);
    }
    // libkrun_init resolves libkrun's exported functions in the process namespace.
    // Each worker loads just one trusted VMM for the lifetime of its one VM.
    let library: Library = unsafe {
        use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
        Library::open(Some(&config.library), RTLD_NOW | RTLD_GLOBAL)?.into()
    };
    let _firmware = unsafe { Library::new(&config.firmware)? };
    #[cfg(target_os = "macos")]
    if unsafe { library.get::<unsafe extern "C" fn() -> i32>(b"krun_create_ctx") }.is_ok() {
        return legacy::run(&config, library);
    }
    krun::run(&config, library)
}
