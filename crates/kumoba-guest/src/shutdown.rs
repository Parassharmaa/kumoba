use std::io;

const PF_KTHREAD: u64 = 0x0020_0000;
struct Process {
    pid: i32,
    start: u64,
    live: bool,
}
fn parse(pid: i32, stat: &str) -> io::Result<Process> {
    let fields = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("invalid process stat"))?
        .1;
    let mut fields = fields.split_whitespace();
    let state = fields
        .next()
        .ok_or_else(|| io::Error::other("missing process state"))?;
    let flags = fields
        .nth(5)
        .and_then(|f| f.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("missing process flags"))?;
    let start_time = fields
        .nth(12)
        .and_then(|f| f.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("missing process start time"))?;
    Ok(Process {
        pid,
        start: start_time,
        live: !matches!(state, "Z" | "X") && flags & PF_KTHREAD == 0,
    })
}
#[cfg(target_os = "linux")]
fn processes() -> io::Result<Vec<Process>> {
    let mut result = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => result.push(parse(pid, &stat)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let own = libc::pid_t::try_from(std::process::id()).ok();
    if !result.iter().any(|p| Some(p.pid) == own) {
        return Err(io::Error::other("proc did not expose the guest agent"));
    }
    Ok(result)
}
#[cfg(target_os = "linux")]
const PIDFD_NONBLOCK: libc::c_uint = libc::O_NONBLOCK as libc::c_uint;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitOutcome {
    Exited,
    TimedOut,
    FallbackPoll,
}

#[cfg(target_os = "linux")]
async fn wait_pidfds(
    pidfds: Vec<std::os::fd::OwnedFd>,
    deadline: tokio::time::Instant,
) -> WaitOutcome {
    let wait = async {
        for fd in pidfds {
            // SAFETY: `fd` is a uniquely owned, open `OwnedFd` (`PIDFD_NONBLOCK`) whose lifetime is
            // transferred to `AsyncFd`, so it stays open for the entire duration of epoll registration.
            let Ok(async_fd) = (unsafe {
                tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
            }) else {
                return WaitOutcome::FallbackPoll;
            };
            if async_fd.readable().await.is_err() {
                return WaitOutcome::FallbackPoll;
            }
        }
        WaitOutcome::Exited
    };
    tokio::time::timeout_at(deadline, wait)
        .await
        .unwrap_or(WaitOutcome::TimedOut)
}

#[cfg(target_os = "linux")]
pub(crate) enum Scope {
    Workloads(std::collections::HashSet<(i32, u64)>),
    BrowserHome(Vec<u8>),
}
#[cfg(target_os = "linux")]
impl Scope {
    pub(crate) fn capture() -> io::Result<Self> {
        Ok(Self::Workloads(
            processes()?
                .into_iter()
                .filter(|p| p.live)
                .map(|p| (p.pid, p.start))
                .collect(),
        ))
    }
    pub(crate) fn browser_session(home: &std::path::Path) -> Self {
        use std::os::unix::ffi::OsStrExt;
        let mut marker = b"HOME=".to_vec();
        marker.extend_from_slice(home.as_os_str().as_bytes());
        Self::BrowserHome(marker)
    }
    fn workloads(&self) -> io::Result<Vec<Process>> {
        let mut selected = Vec::new();
        for process in processes()?.into_iter().filter(|p| p.live) {
            let owns = match self {
                Self::Workloads(bootstrap) => !bootstrap.contains(&(process.pid, process.start)),
                Self::BrowserHome(marker) => {
                    match std::fs::read(format!("/proc/{}/environ", process.pid)) {
                        Ok(environment) => {
                            environment.split(|b| *b == 0).any(|entry| entry == marker)
                        }
                        Err(error)
                            if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) =>
                        {
                            false
                        }
                        Err(error) => return Err(error),
                    }
                }
            };
            if owns {
                selected.push(process);
            }
        }
        Ok(selected)
    }
    fn signal_one_fallback(process: &Process, signal: i32) -> io::Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd};
        // SAFETY: `SYS_pidfd_open` takes a PID and integer flags (`0`) with no pointer
        // arguments; errors are checked immediately below.
        let fd = i32::try_from(unsafe { libc::syscall(libc::SYS_pidfd_open, process.pid, 0) })
            .unwrap_or(-1);
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            if error.raw_os_error() == Some(libc::ENOSYS) {
                let current = match std::fs::read_to_string(format!("/proc/{}/stat", process.pid)) {
                    Ok(stat) => parse(process.pid, &stat)?,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(err) => return Err(err),
                };
                if current.start != process.start {
                    return Ok(());
                }
                // SAFETY: `process.pid` was verified to match `process.start` immediately above
                // and `kill` takes only integer PID and signal values.
                if unsafe { libc::kill(process.pid, signal) } < 0 {
                    let kill_err = io::Error::last_os_error();
                    if kill_err.raw_os_error() != Some(libc::ESRCH) {
                        return Err(kill_err);
                    }
                }
                return Ok(());
            }
            return Err(error);
        }
        // SAFETY: `fd` was checked to be `>= 0` and is a newly opened, uniquely owned pidfd.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let current = match std::fs::read_to_string(format!("/proc/{}/stat", process.pid)) {
            Ok(stat) => parse(process.pid, &stat)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if current.start != process.start {
            return Ok(());
        }
        // SAFETY: `fd` is a valid open pidfd verified to match `process.start`, and a null
        // `siginfo_t` pointer with flags `0` is valid for `pidfd_send_signal`.
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
    fn signal_workloads(
        workloads: &[Process],
        signal: i32,
    ) -> io::Result<(Vec<std::os::fd::OwnedFd>, bool)> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let mut pidfds = Vec::with_capacity(workloads.len());
        let mut fallback_poll = false;
        for process in workloads {
            if fallback_poll {
                Self::signal_one_fallback(process, signal)?;
                continue;
            }
            // SAFETY: `SYS_pidfd_open` takes a PID and integer flags (`PIDFD_NONBLOCK`) with no
            // pointer arguments; errors are checked immediately below.
            let fd = i32::try_from(unsafe {
                libc::syscall(libc::SYS_pidfd_open, process.pid, PIDFD_NONBLOCK)
            })
            .unwrap_or(-1);
            if fd < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    continue;
                }
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOSYS | libc::EINVAL | libc::EMFILE | libc::ENFILE)
                ) {
                    pidfds.clear();
                    fallback_poll = true;
                    Self::signal_one_fallback(process, signal)?;
                    continue;
                }
                return Err(error);
            }
            // SAFETY: `fd` was checked to be `>= 0` and is a newly opened, uniquely owned pidfd.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            let current = match std::fs::read_to_string(format!("/proc/{}/stat", process.pid)) {
                Ok(stat) => parse(process.pid, &stat)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if current.start != process.start {
                continue;
            }
            // SAFETY: `fd` is a valid open pidfd verified to match `process.start`, and a null
            // `siginfo_t` pointer with flags `0` is valid for `pidfd_send_signal`.
            if unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            } < 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
                continue;
            }
            pidfds.push(fd);
        }
        Ok((pidfds, fallback_poll))
    }
    async fn poll_until_exit(&self, deadline: tokio::time::Instant) -> io::Result<Vec<Process>> {
        loop {
            let remaining = self.workloads()?;
            if remaining.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(remaining);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    async fn quiesce_phase(
        &self,
        mut workloads: Vec<Process>,
        signal: i32,
        budget: std::time::Duration,
    ) -> io::Result<Vec<Process>> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let (pidfds, fallback_poll) = Self::signal_workloads(&workloads, signal)?;
            if fallback_poll {
                return self.poll_until_exit(deadline).await;
            }
            match wait_pidfds(pidfds, deadline).await {
                WaitOutcome::Exited => {
                    workloads = self.workloads()?;
                    if workloads.is_empty() || tokio::time::Instant::now() >= deadline {
                        return Ok(workloads);
                    }
                }
                WaitOutcome::TimedOut => return self.workloads(),
                WaitOutcome::FallbackPoll => return self.poll_until_exit(deadline).await,
            }
        }
    }
    pub(crate) async fn quiesce(&self) -> io::Result<()> {
        let workloads = self.workloads()?;
        if workloads.is_empty() {
            return Ok(());
        }
        let remaining = self
            .quiesce_phase(
                workloads,
                libc::SIGTERM,
                std::time::Duration::from_millis(500),
            )
            .await?;
        if remaining.is_empty() {
            return Ok(());
        }
        let remaining = self
            .quiesce_phase(remaining, libc::SIGKILL, std::time::Duration::from_secs(1))
            .await?;
        if !remaining.is_empty() {
            return Err(io::Error::other("guest processes did not exit before sync"));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn stat(name: &str, state: &str, flags: u64) -> String {
        format!("42 ({name}) {state} 1 2 3 4 5 {flags} 0 0 0 0 0 0 0 0 0 0 0 0 123 0")
    }
    #[test]
    fn identifies_live_userspace_without_trusting_process_names() {
        let process = parse(42, &stat("a ) Z 0 ( b\n", "S", 4_194_304)).unwrap();
        assert!(process.live);
        assert_eq!((process.pid, process.start), (42, 123));
        assert!(!parse(42, &stat("zombie", "Z", 0)).unwrap().live);
        assert!(!parse(42, &stat("kernel", "I", PF_KTHREAD)).unwrap().live);
        assert!(parse(42, &stat("io wait", "D", 0)).unwrap().live);
        assert!(parse(42, "bad stat").is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wait_pidfds_wakes_immediately_on_child_exit_and_respects_deadline() {
        use std::os::fd::FromRawFd;
        use std::process::{Command, Stdio};
        let mut child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        // SAFETY: `SYS_pidfd_open` takes a PID and integer flags with no pointer arguments.
        let raw =
            i32::try_from(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, PIDFD_NONBLOCK) })
                .unwrap_or(-1);
        if raw < 0 {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        // SAFETY: `raw` is a newly opened valid pidfd (`>= 0`).
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let short_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(30);
        // SAFETY: `raw` is duplicated into a separate wait or checked via a second pidfd.
        let raw2 =
            i32::try_from(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, PIDFD_NONBLOCK) })
                .unwrap_or(-1);
        assert!(raw2 >= 0);
        // SAFETY: `raw2` is a newly opened valid pidfd (`>= 0`).
        let fd2 = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw2) };
        assert_eq!(
            wait_pidfds(vec![fd2], short_deadline).await,
            WaitOutcome::TimedOut
        );

        let _ = child.kill();
        let long_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let started = tokio::time::Instant::now();
        assert_eq!(
            wait_pidfds(vec![fd], long_deadline).await,
            WaitOutcome::Exited
        );
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        let _ = child.wait();
    }
}
