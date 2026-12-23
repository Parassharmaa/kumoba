use base64::{Engine, engine::general_purpose::STANDARD};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use kumoba_protocol::{AGENT_PORT, EGRESS_PORT, SCREEN_SOCKET, WorkerConfig};
use objc2::{
    AllocAnyThread, DefinedClass, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_foundation::{NSArray, NSData, NSError, NSString, NSURL};
use objc2_virtualization::{
    VZDiskImageStorageDeviceAttachment, VZEntropyDeviceConfiguration,
    VZGraphicsDeviceConfiguration, VZKeyboardConfiguration, VZMACAddress, VZMacAuxiliaryStorage,
    VZMacGraphicsDeviceConfiguration, VZMacGraphicsDisplayConfiguration, VZMacHardwareModel,
    VZMacMachineIdentifier, VZMacOSBootLoader, VZMacPlatformConfiguration,
    VZNATNetworkDeviceAttachment, VZNetworkDeviceConfiguration, VZPointingDeviceConfiguration,
    VZSocketDeviceConfiguration, VZStorageDeviceConfiguration, VZUSBKeyboardConfiguration,
    VZUSBScreenCoordinatePointingDeviceConfiguration, VZVirtioBlockDeviceConfiguration,
    VZVirtioEntropyDeviceConfiguration, VZVirtioNetworkDeviceConfiguration,
    VZVirtioSocketConnection, VZVirtioSocketDevice, VZVirtioSocketDeviceConfiguration,
    VZVirtioSocketListener, VZVirtioSocketListenerDelegate, VZVirtualMachine,
    VZVirtualMachineConfiguration, VZVirtualMachineDelegate, VZVirtualMachineState as State,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

pub type Failure = Box<dyn std::error::Error>;
pub const LIMIT_EXIT: i32 = 75;
const VM_LIMIT_CODE: isize = 6;
const MAX_BRIDGES: usize = 128;
const MAX_EGRESS_BRIDGES: usize = 64;
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
static BRIDGES: AtomicUsize = AtomicUsize::new(0);
static EGRESS_BRIDGES: AtomicUsize = AtomicUsize::new(0);

#[derive(Serialize, Deserialize)]
pub struct Machine {
    pub hardware_model: String,
    pub machine_identifier: String,
    pub cpus: u8,
    pub memory_mib: u32,
}

impl Machine {
    pub fn load(directory: &Path) -> Result<Self, Failure> {
        Ok(serde_json::from_reader(File::open(
            directory.join("machine.json"),
        )?)?)
    }
}

pub struct Shared<T>(pub T);
// SAFETY: `Shared<T>` transfers Objective-C/Virtualization objects whose access is serialized on their owning dispatch queue.
unsafe impl<T> Send for Shared<T> {}
// SAFETY: `Shared<T>` is never accessed concurrently across threads; callers run operations on the owning serial queue.
unsafe impl<T> Sync for Shared<T> {}

pub enum Event {
    Stopped(Option<String>),
    OwnerGone,
}

pub struct VmError {
    pub message: String,
    pub limit: bool,
}

impl From<VmError> for Failure {
    fn from(error: VmError) -> Self {
        error.message.into()
    }
}

pub fn ns_error(error: &NSError) -> VmError {
    VmError {
        message: format!(
            "{} ({} {})",
            error.localizedDescription(),
            error.domain(),
            error.code()
        ),
        limit: error.domain().to_string() == "VZErrorDomain" && error.code() == VM_LIMIT_CODE,
    }
}

pub fn url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

fn data(encoded: &str) -> Result<Retained<NSData>, Failure> {
    Ok(NSData::with_bytes(&STANDARD.decode(encoded)?))
}

pub fn encode(data: &NSData) -> String {
    STANDARD.encode(data.to_vec())
}

pub fn configuration(
    machine: &Machine,
    directory: &Path,
    disk: &Path,
    network: Option<&VZMACAddress>,
) -> Result<Retained<VZVirtualMachineConfiguration>, Failure> {
    // SAFETY: All Virtualization.framework objects are allocated, configured with valid `NSData`/`NSURL` values, and validated via `validateWithError()`.
    unsafe {
        let model = VZMacHardwareModel::initWithDataRepresentation(
            VZMacHardwareModel::alloc(),
            &*data(&machine.hardware_model)?,
        )
        .ok_or("the image has an invalid hardware model")?;
        if !model.isSupported() {
            return Err("this Mac cannot run the image's hardware model".into());
        }
        let identifier = VZMacMachineIdentifier::initWithDataRepresentation(
            VZMacMachineIdentifier::alloc(),
            &*data(&machine.machine_identifier)?,
        )
        .ok_or("the image has an invalid machine identifier")?;
        let platform = VZMacPlatformConfiguration::new();
        platform.setHardwareModel(&model);
        platform.setMachineIdentifier(&identifier);
        let auxiliary = VZMacAuxiliaryStorage::initWithURL(
            VZMacAuxiliaryStorage::alloc(),
            &url(&directory.join("aux.img")),
        );
        platform.setAuxiliaryStorage(Some(&auxiliary));

        let configuration = VZVirtualMachineConfiguration::new();
        configuration.setPlatform(&platform);
        configuration.setBootLoader(Some(&VZMacOSBootLoader::new()));
        configuration.setCPUCount(usize::from(machine.cpus));
        configuration.setMemorySize(u64::from(machine.memory_mib) * 1024 * 1024);

        let attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &url(disk),
            false,
        )
        .map_err(|error| ns_error(&error))?;
        let block = VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            &attachment,
        );
        configuration.setStorageDevices(&NSArray::from_retained_slice(&[
            Retained::into_super(block) as Retained<VZStorageDeviceConfiguration>,
        ]));

        let display =
            VZMacGraphicsDisplayConfiguration::initWithWidthInPixels_heightInPixels_pixelsPerInch(
                VZMacGraphicsDisplayConfiguration::alloc(),
                1440,
                900,
                80,
            );
        let graphics = VZMacGraphicsDeviceConfiguration::new();
        graphics.setDisplays(&NSArray::from_retained_slice(&[display]));
        configuration
            .setGraphicsDevices(&NSArray::from_retained_slice(&[
                Retained::into_super(graphics) as Retained<VZGraphicsDeviceConfiguration>,
            ]));
        configuration.setKeyboards(&NSArray::from_retained_slice(&[Retained::into_super(
            VZUSBKeyboardConfiguration::new(),
        )
            as Retained<VZKeyboardConfiguration>]));
        configuration.setPointingDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZUSBScreenCoordinatePointingDeviceConfiguration::new(),
        )
            as Retained<VZPointingDeviceConfiguration>]));
        configuration.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioEntropyDeviceConfiguration::new(),
        )
            as Retained<VZEntropyDeviceConfiguration>]));
        configuration.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioSocketDeviceConfiguration::new(),
        )
            as Retained<VZSocketDeviceConfiguration>]));
        if let Some(address) = network {
            let device = VZVirtioNetworkDeviceConfiguration::new();
            device.setAttachment(Some(&VZNATNetworkDeviceAttachment::new()));
            device.setMACAddress(address);
            configuration.setNetworkDevices(&NSArray::from_retained_slice(&[
                Retained::into_super(device) as Retained<VZNetworkDeviceConfiguration>,
            ]));
        }
        configuration
            .validateWithError()
            .map_err(|error| ns_error(&error))?;
        Ok(configuration)
    }
}

pub struct DelegateState {
    events: Mutex<mpsc::Sender<Event>>,
    egress: Option<PathBuf>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = DelegateState]
    pub struct Delegate;

    // SAFETY: `Delegate` subclasses `NSObject` and conforms to `NSObjectProtocol`.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: `Delegate` implements the `VZVirtualMachineDelegate` methods with matching Objective-C signatures.
    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _machine: &VZVirtualMachine) {
            self.send(Event::Stopped(None));
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _machine: &VZVirtualMachine, error: &NSError) {
            self.send(Event::Stopped(Some(ns_error(error).message)));
        }
    }

    // SAFETY: `Delegate` implements `VZVirtioSocketListenerDelegate` with matching Objective-C signature.
    unsafe impl VZVirtioSocketListenerDelegate for Delegate {
        #[unsafe(method(listener:shouldAcceptNewConnection:fromSocketDevice:))]
        fn should_accept(
            &self,
            _listener: &VZVirtioSocketListener,
            connection: &VZVirtioSocketConnection,
            _device: &VZVirtioSocketDevice,
        ) -> Bool {
            let Some(egress) = self.ivars().egress.clone() else {
                return Bool::NO;
            };
            // SAFETY: `connection` is valid for the callback duration and `duplicate` clones its fd before returning.
            let Ok(guest) = duplicate(unsafe { connection.fileDescriptor() }) else {
                return Bool::NO;
            };
            let accepted = bridge(&EGRESS_BRIDGES, MAX_EGRESS_BRIDGES, move || {
                if let Ok(host) = UnixStream::connect(&egress) {
                    splice(guest, OwnedFd::from(host));
                }
            });
            Bool::new(accepted)
        }
    }
);

impl Delegate {
    pub fn new(events: mpsc::Sender<Event>, egress: Option<PathBuf>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateState {
            events: Mutex::new(events),
            egress,
        });
        // SAFETY: `this` is freshly allocated with ivars set; calling `-[NSObject init]` completes initialization.
        unsafe { msg_send![super(this), init] }
    }

    fn send(&self, event: Event) {
        if let Ok(events) = self.ivars().events.lock() {
            let _ = events.send(event);
        }
    }
}

fn duplicate(fd: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: `fd` is a live socket descriptor provided by Virtualization.framework.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `copy` is a freshly duplicated, exclusively owned file descriptor (`>= 0`).
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

fn bridge(count: &'static AtomicUsize, limit: usize, work: impl FnOnce() + Send + 'static) -> bool {
    if count.fetch_add(1, Ordering::AcqRel) >= limit {
        count.fetch_sub(1, Ordering::AcqRel);
        return false;
    }
    let spawned = std::thread::Builder::new().spawn(move || {
        work();
        count.fetch_sub(1, Ordering::AcqRel);
    });
    if spawned.is_err() {
        count.fetch_sub(1, Ordering::AcqRel);
    }
    spawned.is_ok()
}

pub fn splice(left: OwnedFd, right: OwnedFd) {
    let (Ok(left_writer), Ok(right_reader)) = (left.try_clone(), right.try_clone()) else {
        return;
    };
    let Ok(forward) = std::thread::Builder::new().spawn(move || {
        let mut reader = File::from(left);
        let mut writer = File::from(right);
        let _ = std::io::copy(&mut reader, &mut writer);
        // SAFETY: `writer` is a live open socket fd owned by this thread.
        unsafe { libc::shutdown(writer.as_raw_fd(), libc::SHUT_WR) };
    }) else {
        return;
    };
    let mut reader = File::from(right_reader);
    let mut writer = File::from(left_writer);
    let _ = std::io::copy(&mut reader, &mut writer);
    // SAFETY: `writer` is a live open socket fd owned by this thread.
    unsafe { libc::shutdown(writer.as_raw_fd(), libc::SHUT_WR) };
    let _ = forward.join();
}

pub struct Vm {
    pub queue: DispatchRetained<DispatchQueue>,
    pub machine: Shared<Retained<VZVirtualMachine>>,
    _delegate: Shared<Retained<Delegate>>,
    listener: Shared<Option<Retained<VZVirtioSocketListener>>>,
}

type Completion = block2::DynBlock<dyn Fn(*mut NSError)>;

impl Vm {
    pub fn new(
        configuration: Retained<VZVirtualMachineConfiguration>,
        events: mpsc::Sender<Event>,
        egress: Option<PathBuf>,
    ) -> Self {
        let queue = DispatchQueue::new("dev.kumoba.vm", None);
        let (sender, receiver) = mpsc::channel();
        let configuration = Shared(configuration);
        let on_queue = queue.clone();
        queue.exec_sync(move || {
            let configuration = configuration;
            // SAFETY: Runs on `on_queue` with a validated `VZVirtualMachineConfiguration` and serial `DispatchQueue`.
            let machine = unsafe {
                VZVirtualMachine::initWithConfiguration_queue(
                    VZVirtualMachine::alloc(),
                    &configuration.0,
                    &on_queue,
                )
            };
            let listening = egress.is_some();
            let delegate = Delegate::new(events, egress);
            // SAFETY: Runs on the VM's serial dispatch queue; `delegate` is retained by `Vm` for `machine`'s lifetime.
            unsafe { machine.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
            let listener = listening.then(|| {
                // SAFETY: Runs on the VM's serial dispatch queue; `delegate` and `listener` are retained by `Vm`.
                unsafe {
                    let listener = VZVirtioSocketListener::new();
                    listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
                    if let Some(device) = socket_device(&machine) {
                        device.setSocketListener_forPort(&listener, EGRESS_PORT);
                    }
                    listener
                }
            });
            let _ = sender.send(Shared((machine, delegate, listener)));
        });
        let Shared((machine, delegate, listener)) =
            receiver.recv().expect("virtual machine queue answered");
        Self {
            queue,
            machine: Shared(machine),
            _delegate: Shared(delegate),
            listener: Shared(listener),
        }
    }

    pub fn call(
        &self,
        operation: impl FnOnce(&VZVirtualMachine, &Completion) + 'static,
    ) -> Result<(), VmError> {
        let (sender, receiver) = mpsc::channel();
        let machine = Shared(self.machine.0.clone());
        let operation = Shared(operation);
        self.queue.exec_async(move || {
            let machine = machine;
            let operation = operation;
            let block = RcBlock::new(move |error: *mut NSError| {
                // SAFETY: Virtualization.framework passes a valid `NSError*` or null for the duration of the callback.
                let result = match unsafe { error.as_ref() } {
                    None => Ok(()),
                    Some(error) => Err(ns_error(error)),
                };
                let _ = sender.send(result);
            });
            (operation.0)(&machine.0, &block);
        });
        receiver.recv().unwrap_or_else(|_| {
            Err(VmError {
                message: "the virtual machine queue stopped".into(),
                limit: false,
            })
        })
    }

    pub fn on_queue<T: 'static>(&self, work: impl FnOnce(&VZVirtualMachine) -> T + 'static) -> T {
        let (sender, receiver) = mpsc::channel();
        let machine = Shared(self.machine.0.clone());
        let work = Shared(work);
        self.queue.exec_sync(move || {
            let machine = machine;
            let work = work;
            let _ = sender.send(Shared((work.0)(&machine.0)));
        });
        receiver.recv().expect("virtual machine queue answered").0
    }

    pub fn connect(&self, port: u32) -> Result<OwnedFd, String> {
        let (sender, receiver) = mpsc::channel();
        let machine = Shared(self.machine.0.clone());
        self.queue.exec_async(move || {
            let machine = machine;
            // SAFETY: Runs on the VM's serial dispatch queue.
            if unsafe { machine.0.state() } != State::Running {
                let _ = sender.send(Err("the virtual machine is not running".into()));
                return;
            }
            // SAFETY: Runs on the VM's serial dispatch queue.
            let Some(device) = (unsafe { socket_device(&machine.0) }) else {
                let _ = sender.send(Err("the virtual machine has no socket device".into()));
                return;
            };
            let block = RcBlock::new(
                move |connection: *mut VZVirtioSocketConnection, error: *mut NSError| {
                    let result = match (
                        // SAFETY: Virtualization.framework passes a valid `VZVirtioSocketConnection*` or null for the duration of the callback.
                        unsafe { connection.as_ref() },
                        // SAFETY: Virtualization.framework passes a valid `NSError*` or null for the duration of the callback.
                        unsafe { error.as_ref() },
                    ) {
                        (Some(connection), None) => duplicate(
                            // SAFETY: `connection` is valid for the callback duration and `duplicate` clones its fd.
                            unsafe { connection.fileDescriptor() },
                        )
                        .map_err(|error| error.to_string()),
                        (_, Some(error)) => Err(ns_error(error).message),
                        (None, None) => Err("no connection".into()),
                    };
                    let _ = sender.send(result);
                },
            );
            // SAFETY: Runs on the VM's serial dispatch queue with a valid socket device and completion block.
            unsafe { device.connectToPort_completionHandler(port, &block) };
        });
        match receiver.recv_timeout(CONNECT_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("guest port {port} did not answer a connection"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("the virtual machine queue stopped".into())
            }
        }
    }

    pub fn start(&self) -> Result<(), VmError> {
        self.call(|machine, done| {
            // SAFETY: Runs on the VM's serial dispatch queue with a valid completion block.
            unsafe { machine.startWithCompletionHandler(done) }
        })
    }

    fn pause(&self) -> Result<(), Failure> {
        if self.on_queue(|vm| {
            // SAFETY: Runs on the VM's serial dispatch queue.
            unsafe { vm.state() == State::Paused }
        }) {
            return Ok(());
        }
        if !self.on_queue(|vm| {
            // SAFETY: Runs on the VM's serial dispatch queue.
            unsafe { vm.canPause() }
        }) {
            return Err("the virtual machine cannot pause in its current state".into());
        }
        crate::macos_screen::before_pause(self);
        self.call(|vm, done| {
            // SAFETY: Runs on the VM's serial dispatch queue with a valid completion block.
            unsafe { vm.pauseWithCompletionHandler(done) }
        })?;
        Ok(())
    }

    fn resume(&self) -> Result<(), VmError> {
        if self.on_queue(|vm| {
            // SAFETY: Runs on the VM's serial dispatch queue.
            unsafe { vm.state() == State::Running }
        }) {
            return Ok(());
        }
        if !self.on_queue(|vm| {
            // SAFETY: Runs on the VM's serial dispatch queue.
            unsafe { vm.canResume() }
        }) {
            return Err(VmError {
                message: "the virtual machine cannot resume in its current state".into(),
                limit: false,
            });
        }
        self.call(|vm, done| {
            // SAFETY: Runs on the VM's serial dispatch queue with a valid completion block.
            unsafe { vm.resumeWithCompletionHandler(done) }
        })
    }

    fn restore(&self, path: PathBuf) -> Result<(), VmError> {
        self.call(move |vm, done| {
            // SAFETY: Runs on the VM's serial dispatch queue with a valid file `NSURL` and completion block.
            unsafe {
                vm.restoreMachineStateFromURL_completionHandler(&url(&path), done);
            }
        })?;
        // Restore leaves the machine paused. Bind the host's egress listener
        // to the restored device before guest processes can reconnect.
        if let Some(listener) = self.listener.0.clone() {
            self.on_queue(move |vm| {
                // SAFETY: Runs on the VM's serial dispatch queue; `listener` is retained by `Vm`.
                unsafe {
                    let device = socket_device(vm).ok_or_else(|| VmError {
                        message: "restored virtual machine has no socket device".into(),
                        limit: false,
                    })?;
                    device.setSocketListener_forPort(&listener, EGRESS_PORT);
                    Ok::<(), VmError>(())
                }
            })?;
        }
        self.resume()
    }

    fn save(&self, path: PathBuf) -> Result<(), Failure> {
        if !self.on_queue(|vm| {
            // SAFETY: Runs on the VM's serial dispatch queue.
            unsafe { vm.state() == State::Paused }
        }) {
            return Err("pause the virtual machine before saving it".into());
        }
        self.call(move |vm, done| {
            // SAFETY: Runs on the VM's serial dispatch queue while paused, with a valid file `NSURL` and completion block.
            unsafe {
                vm.saveMachineStateToURL_completionHandler(&url(&path), done);
            }
        })?;
        Ok(())
    }

    pub fn stop(&self) -> Result<(), VmError> {
        self.call(|machine, done| {
            // SAFETY: Runs on the VM's serial dispatch queue with a valid completion block.
            unsafe { machine.stopWithCompletionHandler(done) }
        })
    }
}

unsafe fn socket_device(machine: &VZVirtualMachine) -> Option<Retained<VZVirtioSocketDevice>> {
    // SAFETY: Caller guarantees this runs on `machine`'s serial dispatch queue.
    let devices = unsafe { machine.socketDevices() };
    devices
        .firstObject()?
        .downcast::<VZVirtioSocketDevice>()
        .ok()
}

pub fn watch_owner(events: mpsc::Sender<Event>) {
    std::thread::spawn(move || {
        let mut byte = [0u8; 1];
        loop {
            match std::io::stdin().read(&mut byte) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
        let _ = events.send(Event::OwnerGone);
    });
}

pub fn serve_agent(vm: &std::sync::Arc<Vm>, socket: &Path) -> Result<(), Failure> {
    let listener = UnixListener::bind(socket)?;
    let vm = vm.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let vm = vm.clone();
            bridge(&BRIDGES, MAX_BRIDGES, move || {
                if let Ok(guest) = vm.connect(AGENT_PORT) {
                    splice(OwnedFd::from(stream), guest);
                }
            });
        }
    });
    Ok(())
}

fn own_identifier(directory: &Path) -> Result<String, Failure> {
    let path = directory.join("identifier");
    match std::fs::read_to_string(&path) {
        Ok(existing) => return Ok(existing),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let identifier = encode(
        // SAFETY: `VZMacMachineIdentifier::new()` creates a fresh valid identifier returning a retained `NSData`.
        &*unsafe { VZMacMachineIdentifier::new().dataRepresentation() },
    );
    let temporary = directory.join(".identifier");
    std::fs::write(&temporary, &identifier)?;
    File::open(&temporary)?.sync_all()?;
    std::fs::rename(&temporary, &path)?;
    Ok(identifier)
}

// One request per connection, serialized even when the caller goes away during
// a save. A late completion must never acknowledge the next lifecycle command.
fn serve_control(
    vm: &std::sync::Arc<Vm>,
    socket: &Path,
    directory: &Path,
    unsupported: Option<String>,
) -> Result<(), Failure> {
    let listener = UnixListener::bind(socket)?;
    let vm = vm.clone();
    let directory = directory.to_owned();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(CONNECT_TIMEOUT));
            let mut line = String::new();
            if BufReader::new(&stream)
                .take(128)
                .read_line(&mut line)
                .is_err()
            {
                continue;
            }
            let Some(command) = line.strip_suffix('\n') else {
                continue;
            };
            let result = match command {
                "pause" => vm.pause(),
                "resume" => vm.resume().map_err(Failure::from),
                "check" => unsupported
                    .as_ref()
                    .map_or(Ok(()), |error| Err(error.clone().into())),
                _ => match command.strip_prefix("save ") {
                    Some(name) if valid_staging(name) && unsupported.is_none() => {
                        vm.save(directory.join(name).join("state.vzvmsave"))
                    }
                    _ => Err("invalid macOS worker command".into()),
                },
            };
            let reply = match result {
                Ok(()) => "ok".to_string(),
                Err(error) => format!("error {}", error.to_string().replace(['\n', '\r'], " ")),
            };
            let _ = writeln!(stream, "{reply}");
        }
    });
    Ok(())
}

fn valid_staging(name: &str) -> bool {
    name.strip_prefix(".saving-").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

// The macOS worker receives a plain v3 config. Its source is either
// the sandbox itself or the memory subdirectory of that same sandbox.
fn machine_source<'a>(
    disk: &'a Path,
    source: &'a Path,
) -> Result<(&'a Path, Option<&'a Path>), Failure> {
    let directory = disk.parent().ok_or("missing machine directory")?;
    if source == directory {
        Ok((directory, None))
    } else if source == directory.join("memory") {
        Ok((directory, Some(source)))
    } else {
        Err("invalid macOS machine source".into())
    }
}

pub fn run(config: &WorkerConfig, source: &Path) -> Result<(), Failure> {
    if config.restore.is_some() {
        return Err("macOS does not use libkrun restore".into());
    }
    let (directory, restore) = machine_source(&config.disk, source)?;
    let mut machine = Machine::load(directory)?;
    machine.machine_identifier = if restore.is_some() {
        std::fs::read_to_string(directory.join("identifier"))?
    } else {
        own_identifier(directory)?
    };
    let configuration = configuration(&machine, directory, &config.disk, None)?;
    // Failure here must not prevent a cold boot or an in-memory pause.
    // SAFETY: `configuration` is a validated `VZVirtualMachineConfiguration` instance.
    let unsupported = unsafe { configuration.validateSaveRestoreSupportWithError() }
        .err()
        .map(|error| {
            format!(
                "this macOS configuration cannot save or restore: {}",
                ns_error(&error).message
            )
        });
    let (events, receiver) = mpsc::channel();
    let vm = Vm::new(configuration, events.clone(), config.egress_socket.clone());
    let started = match restore {
        Some(memory) => {
            if let Some(error) = &unsupported {
                return Err(error.clone().into());
            }
            vm.restore(memory.join("state.vzvmsave"))
        }
        None => vm.start(),
    };
    match started {
        Ok(()) => {}
        Err(error) if error.limit => {
            eprintln!("kumoba-worker: {}", error.message);
            std::process::exit(LIMIT_EXIT);
        }
        Err(error) => return Err(error.into()),
    }
    let vm = std::sync::Arc::new(vm);
    serve_control(
        &vm,
        &config.socket.with_file_name("machine.sock"),
        directory,
        unsupported,
    )?;
    crate::macos_screen::serve(&vm, &config.socket.with_file_name(SCREEN_SOCKET))?;
    serve_agent(&vm, &config.socket)?;
    watch_owner(events);
    std::thread::spawn(move || match receiver.recv() {
        Ok(Event::Stopped(None)) => std::process::exit(0),
        Ok(Event::Stopped(Some(error))) => {
            eprintln!("kumoba-worker: {error}");
            std::process::exit(125);
        }
        Ok(Event::OwnerGone) | Err(_) => {
            let _ = vm.stop();
            std::process::exit(125);
        }
    });
    crate::macos_screen::run_main_loop()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_sources_distinguish_restore_from_cold_boot_without_libkrun() {
        let root = Path::new("/sandbox");
        let disk = root.join("root.raw");
        let memory = root.join("memory");
        assert_eq!(machine_source(&disk, root).unwrap(), (root, None));
        assert_eq!(
            machine_source(&disk, &memory).unwrap(),
            (root, Some(memory.as_path()))
        );
        assert!(machine_source(&disk, Path::new("/other/memory")).is_err());
        assert!(machine_source(&disk, &root.join(".saving-temp")).is_err());
    }

    #[test]
    fn save_targets_are_private_staging_directories() {
        assert!(valid_staging(".saving-aB1234"));
        for name in [
            "",
            "memory",
            ".saving-",
            ".saving-../memory",
            ".saving-a/b",
            "/tmp",
        ] {
            assert!(!valid_staging(name));
        }
    }

    #[test]
    fn a_full_bridge_cap_refuses_only_its_own_kind() {
        static GUEST: AtomicUsize = AtomicUsize::new(0);
        static HOST: AtomicUsize = AtomicUsize::new(0);
        let (release, held) = mpsc::channel::<()>();
        let held = std::sync::Arc::new(Mutex::new(held));
        let hold = {
            let held = held.clone();
            move || {
                let _ = held.lock().unwrap().recv();
            }
        };
        assert!(bridge(&GUEST, 1, hold.clone()));
        assert!(!bridge(&GUEST, 1, hold.clone()));
        assert!(bridge(&HOST, 1, || {}));
        release.send(()).unwrap();
        while GUEST.load(Ordering::Acquire) != 0 || HOST.load(Ordering::Acquire) != 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(bridge(&GUEST, 1, || {}));
    }
}
