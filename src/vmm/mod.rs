use crate::config::{Config, Resolution};
use anyhow::Result;
use colored::*;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VmStatus { Running, Paused, Stopped, NotFound }

/// Real VM termination status: a normal exit code, a signal death, or a
/// backend that only knows the VM stopped without exposing a code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmExit {
    Exited(i32),
    Signaled(i32),
    StoppedUnknown,
}

impl std::fmt::Display for VmExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmExit::Exited(c) => write!(f, "exited with code {}", c),
            VmExit::Signaled(s) => write!(f, "terminated by signal {}", s),
            VmExit::StoppedUnknown => write!(f, "stopped (exit status unavailable)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NetworkMode { User, Bridged, None }

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub name: String,
    pub memory_mb: u32,
    pub cpus: u32,
    pub efi: bool,
    pub disk_image: PathBuf,
    pub disk_vdi: PathBuf,
    pub serial_file: Option<PathBuf>,
    pub network: NetworkMode,
    /// Guest display resolution / GOP policy selected for this run.
    pub resolution: Resolution,
    pub headless: bool,
    pub gdb: bool,
    pub gdb_port: u16,
    pub storage_mode: StorageMode,
    /// Additional raw disks for integration tests (never boot disks).
    pub extra_disks: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StorageMode { Ahci, Ata, Nvme, Virtio }

/// A running VM instance controlled by a backend.
///
/// `serial_path` and `pid` complete the backend contract even though the
/// current headless/test flow reads the serial log directly and does not need a
/// PID (VirtualBox instances are not child processes).
#[allow(dead_code)]
pub trait VmInstance: Send {
    fn serial_path(&self) -> Option<&Path>;
    fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<VmExit>>;
    fn kill(&mut self) -> Result<()>;
    fn pid(&self) -> Option<u32>;
    /// Best-effort diagnostics captured while the VM is still alive after a
    /// failure (QEMU returns `info cpus` + `info registers -a` for all vCPUs).
    fn capture_diagnostics(&self) -> Result<String> {
        Ok(String::new())
    }
}

pub trait HypervisorBackend: Send + Sync {
    fn name(&self) -> &str;
    fn check_prerequisites(&self, cfg: &Config) -> Result<()>;
    fn ensure_vm(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()>;
    fn delete_vm(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()>;
    fn run(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()>;
    fn start_headless(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<Box<dyn VmInstance>>;
    fn stop(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()>;
    fn reset(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()>;
    fn status(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<VmStatus>;
}

pub fn create_backend(name: &str) -> Result<Box<dyn HypervisorBackend>> {
    match name {
        "qemu" => Ok(Box::new(qemu::QemuBackend)),
        "virtualbox" => Ok(Box::new(vbox::VirtualBoxBackend)),
        _ => {
            let plugin_dir = default_plugin_dir();
            match plugin::find_plugin_backend(&plugin_dir, name)? {
                Some(backend) => Ok(Box::new(backend)),
                None => anyhow::bail!(
                    "Unknown backend '{}'. Use: qemu, virtualbox, or load a plugin from '{}'",
                    name,
                    plugin_dir.display()
                ),
            }
        }
    }
}

fn default_plugin_dir() -> std::path::PathBuf {
    std::env::var("NEODEV_PLUGIN_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| std::path::PathBuf::from(h).join(".local/share/neodev/plugins"))
                .unwrap_or_else(|_| std::path::PathBuf::from("/usr/local/lib/neodev/plugins"))
        })
}

pub fn vmcfg_from_config(cfg: &Config) -> VmConfig {
    vmcfg_from_config_net(cfg, None)
}

pub fn vmcfg_from_config_net(cfg: &Config, net_override: Option<&str>) -> VmConfig {
    let network = match net_override {
        Some("bridged") | Some("bridge") => NetworkMode::Bridged,
        Some("none") | Some("disabled") => NetworkMode::None,
        _ => match cfg.vm_network.to_lowercase().as_str() {
            "bridged" | "bridge" => NetworkMode::Bridged,
            "none" | "disabled" => NetworkMode::None,
            _ => NetworkMode::User,
        },
    };
    VmConfig {
        name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
        efi: true, disk_image: cfg.neodos_root.join("disk_image.img"),
        disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
        serial_file: Some(cfg.neodos_root.join("vbox_serial.log")),
        network, resolution: cfg.vm_resolution, headless: false, gdb: false, gdb_port: 1234,
        storage_mode: StorageMode::Ahci,
        extra_disks: Vec::new(),
    }
}

pub fn print_vm_status(status: &VmStatus) {
    match status {
        VmStatus::Running => println!("  Status: {} (running)", "[▶]".bold().green()),
        VmStatus::Paused => println!("  Status: {} (paused)", "[❚❚]".bold().yellow()),
        VmStatus::Stopped => println!("  Status: {} (stopped)", "[■]".bold().blue()),
        VmStatus::NotFound => println!("  Status: {} (not found)", "[?]".bold().red()),
    }
}

mod qemu;
mod vbox;
mod plugin;
