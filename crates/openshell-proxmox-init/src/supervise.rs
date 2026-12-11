//! Run `openshell-sandbox` as PID 1's only child and supervise it.
//!
//! PID 1 reaps every orphan, turns stop requests (signals from LXC, or the
//! ACPI power button in a VM) into a graceful stop of the runtime, and
//! returns the runtime's exit code. Signals arrive through a signalfd, so no
//! signal handlers run.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::plan::InitPlan;
use crate::setup::{Context, InitError};

/// Size of `struct input_event` on 64-bit Linux.
const INPUT_EVENT_SIZE: usize = 24;
const EV_KEY: u16 = 1;
const KEY_POWER: u16 = 116;

/// Signals that ask the guest to stop.
const STOP_SIGNALS: [Signal; 4] = [
    Signal::SIGTERM,
    Signal::SIGINT,
    Signal::SIGHUP,
    Signal::SIGPWR,
];

/// Start the runtime and supervise it until it exits. Returns its exit code.
pub fn run(plan: &InitPlan, mut power_button: Option<File>) -> Result<i32, InitError> {
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGCHLD);
    for signal in STOP_SIGNALS {
        signals.add(signal);
    }
    signals.thread_block().context("block signals")?;
    let signal_fd = SignalFd::with_flags(&signals, SfdFlags::SFD_CLOEXEC).context("signalfd")?;

    let argv = plan.launch_argv();
    // std resets the signal mask in the child before exec.
    let child = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(&plan.env)
        .current_dir("/")
        .stdin(Stdio::null())
        .spawn()
        .context(format!("start {}", argv[0]))?;
    let runtime = Pid::from_raw(i32::try_from(child.id()).context("runtime pid")?);
    eprintln!("openshell-proxmox-init: started sandbox runtime (pid {runtime})");

    let grace = Duration::from_secs(plan.stop_grace_secs);
    let mut stop_deadline: Option<Instant> = None;
    loop {
        let timeout = stop_deadline.map_or(PollTimeout::NONE, |deadline| {
            let left = deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            PollTimeout::try_from(left.min(60_000)).unwrap_or(PollTimeout::ZERO)
        });
        let (signal_ready, button_ready) = {
            let mut fds = vec![PollFd::new(signal_fd.as_fd(), PollFlags::POLLIN)];
            if let Some(button) = &power_button {
                fds.push(PollFd::new(button.as_fd(), PollFlags::POLLIN));
            }
            match poll(&mut fds, timeout) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(error) => return Err(InitError(format!("poll: {error}"))),
            }
            let ready = |fd: &PollFd<'_>| fd.revents().is_some_and(|r| !r.is_empty());
            (ready(&fds[0]), fds.get(1).is_some_and(ready))
        };

        let mut stop_requested =
            if signal_ready && let Some(info) = signal_fd.read_signal().context("read signalfd")? {
                i32::try_from(info.ssi_signo)
                    .ok()
                    .and_then(|n| Signal::try_from(n).ok())
                    .is_some_and(|signal| STOP_SIGNALS.contains(&signal))
            } else {
                false
            };
        if button_ready && let Some(button) = power_button.as_mut() {
            stop_requested |= power_button_pressed(button);
        }

        if let Some(code) = reap(runtime)? {
            eprintln!("openshell-proxmox-init: sandbox runtime exited with {code}");
            return Ok(code);
        }
        if stop_requested && stop_deadline.is_none() {
            eprintln!("openshell-proxmox-init: stopping sandbox runtime");
            let _ = kill(runtime, Signal::SIGTERM);
            stop_deadline = Some(Instant::now() + grace);
        }
        if stop_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            eprintln!("openshell-proxmox-init: runtime did not stop in time; killing it");
            let _ = kill(runtime, Signal::SIGKILL);
            stop_deadline = Some(Instant::now() + Duration::from_secs(5));
        }
    }
}

/// Reap every exited child. Returns the runtime's exit code once it is gone.
fn reap(runtime: Pid) -> Result<Option<i32>, InitError> {
    let mut runtime_code = None;
    loop {
        match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, code)) if pid == runtime => runtime_code = Some(code),
            Ok(WaitStatus::Signaled(pid, signal, _)) if pid == runtime => {
                runtime_code = Some(128 + signal as i32);
            }
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::ECHILD) => return Ok(runtime_code),
            Ok(_) => {} // an orphan; keep reaping
            Err(error) => return Err(InitError(format!("waitpid: {error}"))),
        }
    }
}

/// Drain pending input events; true if one was a power-button press.
fn power_button_pressed(device: &mut File) -> bool {
    let mut buffer = [0_u8; INPUT_EVENT_SIZE * 16];
    let Ok(length) = device.read(&mut buffer) else {
        return false;
    };
    buffer[..length]
        .chunks_exact(INPUT_EVENT_SIZE)
        .any(is_power_press)
}

fn is_power_press(event: &[u8]) -> bool {
    let kind = u16::from_ne_bytes([event[16], event[17]]);
    let code = u16::from_ne_bytes([event[18], event[19]]);
    let value = i32::from_ne_bytes([event[20], event[21], event[22], event[23]]);
    kind == EV_KEY && code == KEY_POWER && value == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: u16, code: u16, value: i32) -> [u8; INPUT_EVENT_SIZE] {
        let mut bytes = [0_u8; INPUT_EVENT_SIZE];
        bytes[16..18].copy_from_slice(&kind.to_ne_bytes());
        bytes[18..20].copy_from_slice(&code.to_ne_bytes());
        bytes[20..24].copy_from_slice(&value.to_ne_bytes());
        bytes
    }

    #[test]
    fn recognizes_power_button_presses_only() {
        assert!(is_power_press(&event(EV_KEY, KEY_POWER, 1)));
        assert!(!is_power_press(&event(EV_KEY, KEY_POWER, 0)), "release");
        assert!(!is_power_press(&event(EV_KEY, 30, 1)), "another key");
        assert!(!is_power_press(&event(0, 0, 0)), "sync event");
    }

    #[test]
    fn reap_without_children_reports_nothing() {
        assert_eq!(reap(Pid::from_raw(i32::MAX)).unwrap(), None);
    }
}
