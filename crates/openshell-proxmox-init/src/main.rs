//! `openshell-proxmox-init lxc|vm`: PID 1 of an OpenShell sandbox guest.

#[cfg(target_os = "linux")]
fn main() {
    use openshell_proxmox_init::{paths, plan::InitPlan, setup, supervise, vm};

    fn read_plan() -> Result<InitPlan, setup::InitError> {
        let bytes = std::fs::read(paths::PLAN_FILE)
            .map_err(|error| setup::InitError(format!("read {}: {error}", paths::PLAN_FILE)))?;
        InitPlan::parse(&bytes).map_err(|error| setup::InitError(error.to_string()))
    }

    // LXC: the container ends when PID 1 exits; Proxmox already set up /dev,
    // /proc, /sys and the hostname.
    fn run_lxc() -> Result<i32, setup::InitError> {
        log_to_channel();
        let plan = read_plan()?;
        setup::prepare_guest(&plan, false)?;
        supervise::run(&plan, None)
    }

    // VM: switch from the initramfs into the root disk first, and power the
    // VM off when the runtime is done.
    fn run_vm() -> Result<i32, setup::InitError> {
        vm::enter_root()?;
        let plan = read_plan()?;
        vm::own_sandbox_dir(&plan)?;
        setup::prepare_guest(&plan, true)?;
        supervise::run(&plan, vm::open_power_button())
    }

    // Nothing records an LXC guest's console, so keep this run's output
    // where the driver can read it.
    fn log_to_channel() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(log) = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(paths::CONSOLE_LOG)
        else {
            return;
        };
        let _ = nix::unistd::dup2(log.as_raw_fd(), 1);
        let _ = nix::unistd::dup2(log.as_raw_fd(), 2);
    }

    let mode = std::env::args().nth(1).unwrap_or_default();
    let result = match mode.as_str() {
        "lxc" => run_lxc(),
        "vm" => run_vm(),
        _ => {
            eprintln!("usage: openshell-proxmox-init lxc|vm");
            std::process::exit(2);
        }
    };
    let code = result.unwrap_or_else(|error| {
        eprintln!("openshell-proxmox-init: {error}");
        1
    });

    if mode == "vm" {
        nix::unistd::sync();
        let _ = nix::sys::reboot::reboot(nix::sys::reboot::RebootMode::RB_POWER_OFF);
    }
    std::process::exit(code);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("openshell-proxmox-init runs only on Linux");
    std::process::exit(2);
}
