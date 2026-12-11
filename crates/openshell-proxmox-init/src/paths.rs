//! Paths and names shared by the driver and the init.

/// Channel directory inside the guest. LXC: a bind mount of the sandbox's
/// host channel directory. VM: a tmpfs filled from fw_cfg.
pub const CHANNEL_DIR: &str = "/.openshell/channel";
/// The init's plan, inside the channel directory.
pub const PLAN_FILE: &str = "/.openshell/channel/init.json";
/// LXC: the init's and runtime's console output, for the driver to show
/// when a sandbox fails to start.
pub const CONSOLE_LOG: &str = "/.openshell/channel/console.log";
/// Files for `openshell-sandbox`, owned by the workload identity.
pub const SANDBOX_DIR: &str = "/.openshell/channel/sandbox";
/// The bootstrap file `openshell-sandbox` is launched with.
pub const BOOTSTRAP_FILE: &str = "/.openshell/channel/sandbox/bootstrap.json";

/// Read-only directory holding the runtime binaries inside the guest.
pub const RUNTIME_DIR: &str = "/opt/openshell/bin";
/// The sandbox runtime binary.
pub const SANDBOX_BINARY: &str = "/opt/openshell/bin/openshell-sandbox";

/// tmpfs the sandbox runtime shares CA material through.
pub const SUPERVISOR_CA_DIR: &str = "/run/openshell-supervisor-ca";

/// fw_cfg prefix for channel files in VMs. A file `<rel>` in the channel
/// directory is passed as `-fw_cfg name=opt/openshell/channel/<rel>,file=...`.
pub const FW_CFG_PREFIX: &str = "opt/openshell/channel";
/// Where the kernel exposes fw_cfg files.
pub const FW_CFG_SYSFS: &str = "/sys/firmware/qemu_fw_cfg/by_name";

/// Inside the VM initramfs: modules to load, in order, one file name per line.
pub const MODULE_ORDER_FILE: &str = "/lib/openshell/modules/order";
/// Inside the VM initramfs: directory holding those modules.
pub const MODULE_DIR: &str = "/lib/openshell/modules";
/// VM root disk (first virtio-blk device).
pub const VM_ROOT_DEVICE: &str = "/dev/vda";
