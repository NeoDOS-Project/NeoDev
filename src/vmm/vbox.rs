use crate::config::{Config, Resolution};
use crate::vmm::{HypervisorBackend, NetworkMode, VmConfig, VmExit, VmInstance, VmStatus};
use anyhow::{Context, Result};
use colored::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, UNIX_EPOCH};

pub struct VirtualBoxBackend;

struct VBoxInstance {
    #[allow(dead_code)]
    serial_file: Option<PathBuf>,
    vm_name: String,
}

impl VmInstance for VBoxInstance {
    fn serial_path(&self) -> Option<&Path> { self.serial_file.as_deref() }
    fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<VmExit>> {
        let deadline = Instant::now() + timeout;
        loop {
            let status = vm_status(&self.vm_name)?;
            if let Some(exit) = stopped_status_exit(status) {
                return Ok(Some(exit));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let step = (deadline - now).min(Duration::from_millis(500));
            std::thread::sleep(step);
        }
    }
    fn kill(&mut self) -> Result<()> { vm_poweroff(&self.vm_name) }
    fn pid(&self) -> Option<u32> { None }
}

impl HypervisorBackend for VirtualBoxBackend {
    fn name(&self) -> &str { "virtualbox" }

    fn check_prerequisites(&self, _cfg: &Config) -> Result<()> {
        if which("VBoxManage").is_none() { anyhow::bail!("VBoxManage not found. Install VirtualBox and ensure VBoxManage is in PATH."); }
        let output = Command::new("VBoxManage").args(["--version"]).output().context("Failed to run VBoxManage --version")?;
        if output.status.success() { println!("  VirtualBox version: {}", String::from_utf8_lossy(&output.stdout).trim()); }
        else { anyhow::bail!("VBoxManage reported an error. Is VirtualBox properly installed?"); }
        Ok(())
    }

    fn ensure_vm(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        let name = &vmcfg.name;
        let _ = vm_poweroff(name);
        std::thread::sleep(Duration::from_millis(500));

        // Single authoritative raw image -> VDI synchronization path. Handles a
        // missing raw image (error), a missing VDI (convert) and a stale VDI
        // (reconvert), detaching the existing medium first when the VM exists.
        ensure_vdi_current(vmcfg)?;

        let vdi_path = &vmcfg.disk_vdi;

        if vm_exists(name) { println!("  VM '{}' already exists, reconfiguring", name); modify_vm(cfg, name, vmcfg)?; attach_storage(name, vdi_path)?; return Ok(()); }

        println!("  Creating VirtualBox VM '{}'...", name);
        let status = Command::new("VBoxManage").args(["createvm", "--name", name, "--ostype", "Linux_64", "--register"]).status().context("Failed to create VM")?;
        if !status.success() { anyhow::bail!("VBoxManage createvm failed"); }
        modify_vm(cfg, name, vmcfg)?;
        attach_storage(name, vdi_path)?;
        println!("  VM '{}' created successfully", name);
        Ok(())
    }

    fn delete_vm(&self, _cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        let name = &vmcfg.name;
        if !vm_exists(name) { println!("  VM '{}' does not exist", name); return Ok(()); }
        println!("  Deleting VM '{}'...", name);
        Command::new("VBoxManage").args(["unregistervm", name, "--delete"]).status().context("Failed to delete VM")?;
        println!("  VM '{}' deleted", name);
        Ok(())
    }

    fn run(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        let name = &vmcfg.name;
        println!("{} NeoDOS VirtualBox Session", "[*]".bold().cyan()); println!();
        self.ensure_vm(cfg, vmcfg)?;

        let start_type = if vmcfg.headless { "headless" } else { "gui" };
        println!("  Starting VM '{}' (type: {})...", name, start_type);
        let output = Command::new("VBoxManage").args(["startvm", name, "--type", start_type])
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).output().context("Failed to start VM")?;
        if !output.status.success() { anyhow::bail!("Failed to start VM: {}", String::from_utf8_lossy(&output.stderr)); }

        loop {
            std::thread::sleep(Duration::from_secs(2));
            match vm_status(name)? { VmStatus::Running | VmStatus::Paused => {}, _ => { println!(); println!("{} VM stopped", "[*]".bold().cyan()); break; } }
        }
        Ok(())
    }

    fn start_headless(&self, _cfg: &Config, vmcfg: &VmConfig) -> Result<Box<dyn VmInstance>> {
        let name = &vmcfg.name;
        if !vm_exists(name) { anyhow::bail!("VM '{}' does not exist. Run 'neodev vm create' first.", name); }
        if matches!(vm_status(name)?, VmStatus::Running | VmStatus::Paused) {
            anyhow::bail!("VM '{}' is already running. Stop it before running tests.", name);
        }
        // `neodev test` reaches the VM through this entry point, so the VDI must
        // be refreshed here too rather than only in `ensure_vm`.
        ensure_vdi_current(vmcfg)?;
        // Point the guest COM1 at this session's serial log so the harness can
        // read the boot/tests. Without this, headless tests write to whatever
        // log the previous `run` configured and the reader sees nothing.
        configure_display_resolution(name, vmcfg.resolution)?;
        configure_serial(name, vmcfg)?;
        let output = Command::new("VBoxManage").args(["startvm", name, "--type", "headless"]).output().context("Failed to start VM headless")?;
        if !output.status.success() { anyhow::bail!("Failed to start VM headless: {}", String::from_utf8_lossy(&output.stderr)); }
        std::thread::sleep(Duration::from_secs(3));
        Ok(Box::new(VBoxInstance { serial_file: vmcfg.serial_file.clone(), vm_name: name.clone() }))
    }

    fn stop(&self, _cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        let name = &vmcfg.name;
        println!("  Stopping VM '{}'...", name);
        let status = Command::new("VBoxManage").args(["controlvm", name, "acpipowerbutton"]).status().context("Failed to send ACPI poweroff")?;
        if status.success() {
            for _ in 0..10 { std::thread::sleep(Duration::from_secs(1)); match vm_status(name)? { VmStatus::Stopped | VmStatus::NotFound => { println!("  VM stopped gracefully"); return Ok(()); } _ => {} } }
            println!("  ACPI timeout, forcing poweroff...");
        }
        vm_poweroff(name)?;
        println!("  VM powered off");
        Ok(())
    }

    fn reset(&self, _cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        Command::new("VBoxManage").args(["controlvm", &vmcfg.name, "reset"]).status().context("Failed to reset VM")?;
        Ok(())
    }

    fn status(&self, _cfg: &Config, vmcfg: &VmConfig) -> Result<VmStatus> { vm_status(&vmcfg.name) }
}

fn which(cmd: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        for dir in std::env::split_paths(&paths) { let full = dir.join(cmd); if full.is_file() { return Some(full); } }
        None
    })
}

/// VirtualBox does not expose a trustworthy guest exit code via status alone;
/// never synthesize success (Some(0)). A stopped or vanished VM is an
/// unknown-exit failure, never "still running forever".
fn stopped_status_exit(status: VmStatus) -> Option<VmExit> {
    match status {
        VmStatus::Running | VmStatus::Paused => None,
        VmStatus::Stopped | VmStatus::NotFound => Some(VmExit::StoppedUnknown),
    }
}

fn vm_exists(name: &str) -> bool {
    Command::new("VBoxManage").args(["showvminfo", name]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

fn vm_status(name: &str) -> Result<VmStatus> {
    if !vm_exists(name) { return Ok(VmStatus::NotFound); }
    let output = Command::new("VBoxManage").args(["showvminfo", name, "--machinereadable"]).output().context("Failed to get VM status")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.contains("VMState=\"running\"") { Ok(VmStatus::Running) }
    else if stdout.contains("VMState=\"paused\"") { Ok(VmStatus::Paused) }
    else { Ok(VmStatus::Stopped) }
}

fn vm_poweroff(name: &str) -> Result<()> {
    vm_poweroff_with(Path::new("VBoxManage"), name)
}

fn vm_poweroff_with(vboxmanage: &Path, name: &str) -> Result<()> {
    let output = Command::new(vboxmanage)
        .args(["controlvm", name, "poweroff"])
        .output()
        .with_context(|| format!("Failed to run VBoxManage controlvm '{}' poweroff", name))?;
    if !output.status.success() {
        anyhow::bail!(
            "VBoxManage controlvm '{}' poweroff failed (status {}): {}",
            name,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Result of the raw image -> VDI synchronization decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdiSyncOutcome {
    /// The existing VDI is already at least as new as the raw image.
    Current,
    /// The VDI was created or regenerated from the raw image.
    Converted,
}

/// Identity of the raw disk image used for the freshness decision.
///
/// VirtualBox bumps the VDI file mtime on **every VM run**, so comparing the raw
/// image's mtime against the VDI's own mtime is unreliable: after one boot the
/// VDI always looks "newer" and is never regenerated, so the VM keeps running a
/// stale disk. Freshness is therefore decided against a sidecar *stamp* that
/// records exactly which raw image the VDI was last converted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageStamp {
    /// Raw image modification time, in whole seconds since the Unix epoch.
    pub secs: u64,
    /// Raw image size, in bytes.
    pub size: u64,
}

/// Deterministic freshness policy for the raw image -> VDI relation.
///
/// A conversion is required unless the VDI exists *and* its stamp sidecar
/// records exactly the current raw image.
pub fn needs_vdi_conversion(
    current: ImageStamp,
    vdi_present: bool,
    recorded: Option<ImageStamp>,
) -> bool {
    !(vdi_present && recorded == Some(current))
}

/// Sidecar that records the raw image the VDI was last converted from.
fn vdi_stamp_path(vdi: &Path) -> PathBuf {
    let mut s = vdi.as_os_str().to_owned();
    s.push(".stamp");
    PathBuf::from(s)
}

/// Identity of the raw image, failing clearly if it is absent (the caller must
/// never silently continue with a stale VDI).
fn image_stamp(raw: &Path) -> Result<ImageStamp> {
    let meta = std::fs::metadata(raw).with_context(|| {
        format!(
            "Raw disk image not found: {}\nRun 'neodev build --image' first.",
            raw.display()
        )
    })?;
    let mtime = meta
        .modified()
        .with_context(|| format!("Cannot read modification time of {}", raw.display()))?;
    let secs = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(ImageStamp { secs, size: meta.len() })
}

fn read_stamp(stamp: &Path) -> Option<ImageStamp> {
    let text = std::fs::read_to_string(stamp).ok()?;
    let mut it = text.split_whitespace();
    Some(ImageStamp {
        secs: it.next()?.parse().ok()?,
        size: it.next()?.parse().ok()?,
    })
}

fn write_stamp(stamp: &Path, s: ImageStamp) -> Result<()> {
    std::fs::write(stamp, format!("{} {}\n", s.secs, s.size))
        .with_context(|| format!("Cannot write VDI stamp {}", stamp.display()))
}

/// Single authoritative raw image -> VDI synchronization path.
///
/// Owns the freshness policy and the attachment lifecycle so that `run`
/// (`ensure_vm`) and `test` (`start_headless`) cannot drift apart. It:
///   1. fails clearly when the raw image is missing;
///   2. converts when the VDI is missing or its stamp does not match the raw image;
///   3. refuses to touch the medium while the VM is running;
///   4. detaches the medium before replacing the VDI and re-attaches it after;
///   5. verifies the resulting VDI exists and records the new stamp.
pub fn ensure_vdi_current(vmcfg: &VmConfig) -> Result<VdiSyncOutcome> {
    let raw = &vmcfg.disk_image;
    let vdi = &vmcfg.disk_vdi;

    // Case D: the raw image must exist. Never fall back to a stale VDI.
    let current = image_stamp(raw)?;
    let stamp = vdi_stamp_path(vdi);
    let recorded = read_stamp(&stamp);
    let vdi_present = vdi.exists();

    if !needs_vdi_conversion(current, vdi_present, recorded) {
        // Case B: the VDI was converted from exactly this raw image.
        return Ok(VdiSyncOutcome::Current);
    }

    let name = &vmcfg.name;
    let vm_present = vm_exists(name);
    if vm_present {
        let status = vm_status(name)?;
        if matches!(status, VmStatus::Running | VmStatus::Paused) {
            anyhow::bail!(
                "VM '{}' is {} and its disk image is stale (VDI '{}' was not converted from the current '{}').\n\
                 Stop the VM before running so NeoDev can regenerate the VDI.",
                name,
                if status == VmStatus::Running { "running" } else { "paused" },
                vdi.display(),
                raw.display()
            );
        }
        // Case A/C with an existing VM: detach before touching the file so we
        // never delete or overwrite a VDI that is currently attached.
        detach_medium(name, vdi)?;
    }

    if vdi_present {
        println!("  Disk image changed since last conversion, re-converting...");
    } else {
        println!("  VDI '{}' not found, creating...", vdi.display());
    }

    // Case A/C/E: convert and fail loudly on any error.
    convert_to_vdi(raw, vdi)?;

    if !vdi.exists() {
        anyhow::bail!(
            "VDI '{}' does not exist after converting from '{}'",
            vdi.display(),
            raw.display()
        );
    }
    write_stamp(&stamp, current)?;

    if vm_present {
        attach_medium(name, vdi)?;
    }

    println!("  VDI is current: {}", vdi.display());
    Ok(VdiSyncOutcome::Converted)
}

fn convert_to_vdi(raw_path: &Path, vdi_path: &Path) -> Result<()> {
    convert_to_vdi_with(Path::new("VBoxManage"), raw_path, vdi_path)
}

/// Run `VBoxManage convertfromraw`, returning a rich error (source image,
/// destination VDI, exit status and captured output) on failure. Takes the
/// VBoxManage path so the conversion can be exercised by tests without a
/// VirtualBox installation.
fn convert_to_vdi_with(vboxmanage: &Path, raw_path: &Path, vdi_path: &Path) -> Result<()> {
    println!("  Converting {} -> {}...", raw_path.display(), vdi_path.display());
    if vdi_path.exists() {
        std::fs::remove_file(vdi_path).with_context(|| {
            format!("Failed to remove stale VDI {}", vdi_path.display())
        })?;
    }
    let output = Command::new(vboxmanage)
        .arg("convertfromraw")
        .arg(raw_path)
        .arg(vdi_path)
        .arg("--format")
        .arg("VDI")
        .output()
        .with_context(|| {
            format!(
                "Failed to run VBoxManage convertfromraw ({} -> {})",
                raw_path.display(),
                vdi_path.display()
            )
        })?;
    if !output.status.success() {
        anyhow::bail!(
            "VBoxManage convertfromraw failed\n  source image: {}\n  destination VDI: {}\n  exit status: {}\n  stdout: {}\n  stderr: {}",
            raw_path.display(),
            vdi_path.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    if !vdi_path.exists() {
        anyhow::bail!(
            "VBoxManage convertfromraw reported success but '{}' was not created",
            vdi_path.display()
        );
    }
    println!("  VDI created: {}", vdi_path.display());
    Ok(())
}

/// Find the storage slot (`port`, `device`) that currently holds `vdi`, if any.
fn find_attached_slot(name: &str, vdi: &Path) -> Option<(String, String)> {
    let output = Command::new("VBoxManage")
        .args(["showvminfo", name, "--machinereadable"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let info = String::from_utf8_lossy(&output.stdout);
    let vdi_str = vdi.to_string_lossy();
    for line in info.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else { continue; };
        if value.trim_matches('"') != vdi_str {
            continue;
        }
        // Attached media are reported as e.g. "AHCI-0-0"="/path/disk_image.vdi".
        let key = key.trim_matches('"');
        let mut parts = key.rsplitn(3, '-');
        let device = parts.next()?;
        let port = parts.next()?;
        if !port.is_empty() && !device.is_empty() {
            return Some((port.to_string(), device.to_string()));
        }
    }
    None
}

/// Detach `vdi` from the VM (if attached) and unregister the medium record,
/// without deleting the file. Used before a regeneration or (re)attachment.
fn detach_medium(name: &str, vdi: &Path) -> Result<()> {
    if let Some((port, device)) = find_attached_slot(name, vdi) {
        let status = Command::new("VBoxManage")
            .args([
                "storageattach", name, "--storagectl", "AHCI",
                "--port", &port, "--device", &device,
                "--type", "hdd", "--medium", "none",
            ])
            .status()
            .context("Failed to detach VDI from VM")?;
        if !status.success() {
            anyhow::bail!("Failed to detach '{}' from VM '{}'", vdi.display(), name);
        }
        println!("  Detached {} from VM '{}'", vdi.display(), name);
    }
    // Drop the stale medium registration. The file is left in place; the
    // conversion step is responsible for replacing it.
    let _ = Command::new("VBoxManage").arg("closemedium").arg("disk").arg(vdi).status();
    Ok(())
}

fn ahci_controller_exists(name: &str) -> bool {
    Command::new("VBoxManage")
        .args(["showvminfo", name, "--machinereadable"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).lines().any(|l| {
                let l = l.trim();
                l.starts_with("storagecontrollername") && l.ends_with("\"AHCI\"")
            })
        })
        .unwrap_or(false)
}

/// Ensure the AHCI controller exists, creating it only when missing so an
/// existing controller (and its other settings) is preserved.
fn ensure_ahci_controller(name: &str) -> Result<()> {
    if ahci_controller_exists(name) {
        return Ok(());
    }
    let status = Command::new("VBoxManage")
        .args(["storagectl", name, "--name", "AHCI", "--add", "sata", "--controller", "IntelAhci"])
        .status()
        .context("Failed to create AHCI controller")?;
    if !status.success() {
        anyhow::bail!("Failed to create AHCI controller on VM '{}'", name);
    }
    Ok(())
}

/// Attach `vdi` to the VM's AHCI port 0 / device 0, creating the controller if
/// needed. Other VM settings (firmware, chipset, network, MAC) are untouched.
fn attach_medium(name: &str, vdi: &Path) -> Result<()> {
    ensure_ahci_controller(name)?;
    let status = Command::new("VBoxManage")
        .args([
            "storageattach", name, "--storagectl", "AHCI",
            "--port", "0", "--device", "0",
            "--type", "hdd",
        ])
        .arg("--medium")
        .arg(vdi)
        .status()
        .context("Failed to attach VDI to VM")?;
    if !status.success() {
        anyhow::bail!("Failed to attach '{}' to VM '{}'", vdi.display(), name);
    }
    Ok(())
}

/// Arguments for `VBoxManage modifyvm` that enable VRDE, or an empty list when
/// VRDE is disabled (leaving any manually configured value untouched).
///
/// `Security/ServerCertificate` and `Security/ServerPrivateKey` must be set
/// together, otherwise VirtualBox rejects the TLS endpoint at connect time.
fn vrde_args(cfg: &Config) -> Result<Vec<String>> {
    if !cfg.vbox_vrde {
        return Ok(Vec::new());
    }
    if cfg.vbox_vrde_certificate.is_some() != cfg.vbox_vrde_private_key.is_some() {
        anyhow::bail!(
            "[virtualbox] vrde_certificate and vrde_private_key must be configured together"
        );
    }

    let mut args = vec![
        "--vrde".into(), "on".into(),
        "--vrdeport".into(), cfg.vbox_vrde_port.to_string(),
        "--vrdeaddress".into(), cfg.vbox_vrde_address.clone(),
    ];
    if let Some(cert) = &cfg.vbox_vrde_certificate {
        let key = cfg
            .vbox_vrde_private_key
            .as_ref()
            .expect("presence checked above");
        args.push("--vrde-property".into());
        args.push(format!("Security/ServerCertificate={}", cert.display()));
        args.push("--vrde-property".into());
        args.push(format!("Security/ServerPrivateKey={}", key.display()));
    }
    Ok(args)
}

fn modify_vm(cfg: &Config, name: &str, vmcfg: &VmConfig) -> Result<()> {
    Command::new("VBoxManage").args(["modifyvm", name, "--memory", &vmcfg.memory_mb.to_string()]).status()?;
    Command::new("VBoxManage").args(["modifyvm", name, "--cpus", &vmcfg.cpus.to_string()]).status()?;
    if vmcfg.efi { Command::new("VBoxManage").args(["modifyvm", name, "--firmware", "efi"]).status()?; }
    Command::new("VBoxManage").args(["modifyvm", name, "--chipset", "ich9"]).status()?;
    configure_display_resolution(name, vmcfg.resolution)?;

    configure_serial(name, vmcfg)?;

    // VRDE (VirtualBox's built-in RDP server) is host-level config: apply it
    // only when enabled so a manually configured VM keeps its settings.
    let vrde = vrde_args(cfg)?;
    if !vrde.is_empty() {
        let status = Command::new("VBoxManage")
            .args(["modifyvm", name])
            .args(&vrde)
            .status()
            .context("Failed to configure VRDE")?;
        if !status.success() {
            anyhow::bail!("Failed to configure VRDE on VM '{}'", name);
        }
        println!("  VRDE (RDP):    {}:{}", cfg.vbox_vrde_address, cfg.vbox_vrde_port);
    }

    match vmcfg.network {
        NetworkMode::User => { modify_vm_network(name, &["--nic1", "nat", "--nictype1", "82540EM", "--cableconnected1", "on"])?; }
        NetworkMode::Bridged => {
            ensure_bridged_driver()?;
            let bridge_iface = detect_bridge_interface();
            modify_vm_network(name, &["--nic1", "bridged", "--bridgeadapter1", &bridge_iface, "--nictype1", "82540EM", "--cableconnected1", "on", "--nicpromisc1", "allow-all"])?;
            println!("  Bridged network via: {}", bridge_iface);
        }
        NetworkMode::None => { modify_vm_network(name, &["--nic1", "none"])?; }
    }
    Ok(())
}

/// Apply a `modifyvm` network change and surface VirtualBox's stderr when it
/// fails. The previous code used `.status()?`, which treated a non-zero exit as
/// success and left the VM on its old network configuration.
fn modify_vm_network(name: &str, args: &[&str]) -> Result<()> {
    let output = Command::new("VBoxManage")
        .args(["modifyvm", name])
        .args(args)
        .output()
        .context("Failed to run VBoxManage modifyvm for networking")?;
    if !output.status.success() {
        anyhow::bail!(
            "VBoxManage modifyvm failed for VM '{}' ({}): {}",
            name,
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Bridged networking needs VirtualBox's host network filter driver. Report a
/// fixable host problem instead of letting `VBoxManage` fail later with the
/// opaque `VERR_SUPDRV_COMPONENT_NOT_FOUND`.
fn ensure_bridged_driver() -> Result<()> {
    if Path::new("/sys/module/vboxnetflt").exists() {
        return Ok(());
    }
    anyhow::bail!(
        "Bridged networking requires the VirtualBox host network driver (vboxnetflt), \
         which is not loaded.\n  On the VM host run:\n    sudo modprobe vboxnetflt\n    \
         echo vboxnetflt | sudo tee /etc/modules-load.d/virtualbox-bridged.conf"
    )
}

/// Apply the VirtualBox UEFI GOP resolution policy.
///
/// VirtualBox's EFI firmware reads the preferred mode from the
/// `VBoxInternal2/EfiGraphicsResolution` extradata (`WIDTHxHEIGHT`). `Default`
/// clears it; `Disabled` uses the `none` graphics controller so the firmware
/// exposes no GOP (serial fallback path); `Fixed` restores the VGA controller
/// and sets the requested mode.
fn configure_display_resolution(name: &str, resolution: Resolution) -> Result<()> {
    match resolution {
        Resolution::Default => {
            Command::new("VBoxManage")
                .args(["modifyvm", name, "--graphicscontroller", "vboxvga"])
                .status()
                .context("Failed to restore VirtualBox graphics controller")?;
            // No value deletes an existing extradata key; ignore absence.
            let _ = Command::new("VBoxManage")
                .args(["setextradata", name, "VBoxInternal2/EfiGraphicsResolution"])
                .status();
        }
        Resolution::Disabled => {
            let status = Command::new("VBoxManage")
                .args(["modifyvm", name, "--graphicscontroller", "none"])
                .status()
                .context("Failed to disable VirtualBox graphics controller")?;
            if !status.success() {
                anyhow::bail!("Failed to disable graphics controller on VM '{}'", name);
            }
            println!("  Display:       disabled (no GOP)");
        }
        Resolution::Fixed { width, height } => {
            let status = Command::new("VBoxManage")
                .args(["modifyvm", name, "--graphicscontroller", "vboxvga"])
                .status()
                .context("Failed to configure VirtualBox graphics controller")?;
            if !status.success() {
                anyhow::bail!("Failed to configure graphics controller on VM '{}'", name);
            }
            let mode = format!("{width}x{height}");
            let status = Command::new("VBoxManage")
                .args(["setextradata", name, "VBoxInternal2/EfiGraphicsResolution", &mode])
                .status()
                .context("Failed to set VirtualBox UEFI graphics resolution")?;
            if !status.success() {
                anyhow::bail!("Failed to set UEFI graphics resolution {} on VM '{}'", mode, name);
            }
            println!("  Display:       {} (UEFI GOP)", mode);
        }
    }
    Ok(())
}

/// Point the guest COM1 at `vmcfg.serial_file` (or `vbox_serial.log` in the
/// current directory when unset). Shared by `modify_vm` (interactive runs) and
/// `start_headless` (test/dhcp), so both produce a readable serial log.
fn configure_serial(name: &str, vmcfg: &VmConfig) -> Result<()> {
    let serial_path = vmcfg.serial_file.as_deref()
        .map(|p| if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default().join("vbox_serial.log"));
    if let Some(parent) = serial_path.parent() { let _ = std::fs::create_dir_all(parent); }
    let status = Command::new("VBoxManage")
        .args(["modifyvm", name, "--uart1", "0x3F8", "4", "--uartmode1", "file"])
        .arg(&serial_path)
        .status()
        .context("Failed to configure VM serial port")?;
    if !status.success() {
        anyhow::bail!("Failed to configure serial port on VM '{}'", name);
    }
    Ok(())
}

fn attach_storage(name: &str, vdi_path: &Path) -> Result<()> {
    // Detach any medium at the NeoDev slot and unregister the old record, then
    // re-attach the (possibly regenerated) VDI. The controller is preserved.
    detach_medium(name, vdi_path)?;
    attach_medium(name, vdi_path)?;
    Ok(())
}

fn detect_bridge_interface() -> String {
    let mut ethernet_candidates: Vec<String> = Vec::new();
    let mut wifi_candidates: Vec<String> = Vec::new();
    let mut fallback: Option<String> = None;

    if let Ok(output) = Command::new("ip").args(["-o", "link", "show"]).output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() < 2 { continue; }
            let iface = parts[1].trim().to_string();
            if iface == "lo" || iface.starts_with("tap") || iface.starts_with("docker") || iface.starts_with("vbox") || iface.starts_with("virbr") || iface.starts_with("br-") { continue; }
            let is_up = std::fs::read_to_string(format!("/sys/class/net/{}/operstate", iface)).map(|s| s.trim() == "up").unwrap_or(false);
            if !is_up { continue; }
            let has_carrier = std::fs::read_to_string(format!("/sys/class/net/{}/carrier", iface)).map(|s| s.trim() == "1").unwrap_or(false);
            if !has_carrier { continue; }
            let is_wireless = std::fs::read_to_string(format!("/sys/class/net/{}/uevent", iface)).map(|s| s.contains("DEVTYPE=wlan") || s.contains("DEVTYPE=wifi")).unwrap_or(false);
            let is_ethernet = !is_wireless;
            let has_ip = has_ip_address(&iface);
            if is_ethernet {
                if has_ip { ethernet_candidates.push(iface.clone()); }
                if fallback.is_none() { fallback = Some(iface.clone()); }
            } else {
                wifi_candidates.push(iface.clone());
            }
        }
    }

    let selected = ethernet_candidates.first().or_else(|| wifi_candidates.first()).or(fallback.as_ref()).map(|s| s.to_string()).unwrap_or_else(|| "eth0".to_string());
    println!("  Selected: {} for bridged networking", selected);
    selected
}

fn has_ip_address(iface: &str) -> bool {
    Command::new("ip").args(["-4", "addr", "show", "dev", iface]).output().map(|o| String::from_utf8_lossy(&o.stdout).contains("inet ")).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_or_missing_vm_is_unknown_exit_not_running_forever() {
        assert_eq!(stopped_status_exit(VmStatus::Running), None);
        assert_eq!(stopped_status_exit(VmStatus::Paused), None);
        assert_eq!(
            stopped_status_exit(VmStatus::Stopped),
            Some(VmExit::StoppedUnknown)
        );
        assert_eq!(
            stopped_status_exit(VmStatus::NotFound),
            Some(VmExit::StoppedUnknown)
        );
    }

    #[cfg(unix)]
    #[test]
    fn vm_poweroff_checks_vboxmanage_status() {
        let dir = unique_temp_dir("poweroff-fail");
        let script = dir.join("fake-VBoxManage");
        write_executable(&script, "#!/bin/sh\necho 'not running' >&2\nexit 4\n");
        let err = vm_poweroff_with(&script, "NeoDOS").unwrap_err();
        let msg = format!("{:#}", err);
        assert!(msg.contains("poweroff failed"), "{msg}");
        assert!(msg.contains("not running"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);

        let dir = unique_temp_dir("poweroff-ok");
        let script = dir.join("fake-VBoxManage");
        write_executable(&script, "#!/bin/sh\nexit 0\n");
        vm_poweroff_with(&script, "NeoDOS").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vrde_args_are_empty_when_disabled() {
        let cfg = Config::default(Path::new("/tmp/neodos"));
        assert!(vrde_args(&cfg).unwrap().is_empty());
    }

    #[test]
    fn vrde_args_enable_and_carry_endpoint() {
        let mut cfg = Config::default(Path::new("/tmp/neodos"));
        cfg.vbox_vrde = true;
        cfg.vbox_vrde_port = 5001;
        cfg.vbox_vrde_address = "127.0.0.1".into();
        assert_eq!(
            vrde_args(&cfg).unwrap(),
            vec!["--vrde", "on", "--vrdeport", "5001", "--vrdeaddress", "127.0.0.1"]
        );
    }

    #[test]
    fn vrde_args_carry_tls_certificate_and_key() {
        let mut cfg = Config::default(Path::new("/tmp/neodos"));
        cfg.vbox_vrde = true;
        cfg.vbox_vrde_certificate = Some(PathBuf::from("/etc/vrde/server.crt"));
        cfg.vbox_vrde_private_key = Some(PathBuf::from("/etc/vrde/server.key"));
        let args = vrde_args(&cfg).unwrap();
        assert!(args.contains(&"Security/ServerCertificate=/etc/vrde/server.crt".to_string()));
        assert!(args.contains(&"Security/ServerPrivateKey=/etc/vrde/server.key".to_string()));
        assert_eq!(args.iter().filter(|a| *a == "--vrde-property").count(), 2);
    }

    #[test]
    fn vrde_args_reject_unpaired_tls_material() {
        let mut cfg = Config::default(Path::new("/tmp/neodos"));
        cfg.vbox_vrde = true;
        cfg.vbox_vrde_certificate = Some(PathBuf::from("/etc/vrde/server.crt"));
        assert!(vrde_args(&cfg).is_err());
    }

    #[test]
    fn test_detect_bridge_interface_not_empty() {
        let iface = detect_bridge_interface();
        assert!(!iface.is_empty(), "interface name should not be empty");
        assert!(!iface.contains(' '), "interface name should not contain spaces");
        assert_ne!(iface, "lo", "should not return loopback");
    }

    #[test]
    fn test_detect_returns_real_ethernet() {
        let output = Command::new("ip").args(["-o", "link", "show"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let active_eth: Vec<String> = stdout.lines().filter_map(|line| {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() < 2 { return None; }
            let iface = parts[1].trim().to_string();
            // Mirror the exclusions of `detect_bridge_interface` so both sets agree.
            if iface == "lo" || iface.starts_with("tap") || iface.starts_with("docker")
                || iface.starts_with("vbox") || iface.starts_with("virbr") || iface.starts_with("br-") {
                return None;
            }
            let up = std::fs::read_to_string(format!("/sys/class/net/{}/operstate", iface)).map(|s| s.trim() == "up").unwrap_or(false);
            let car = std::fs::read_to_string(format!("/sys/class/net/{}/carrier", iface)).map(|s| s.trim() == "1").unwrap_or(false);
            if up && car { Some(iface) } else { None }
        }).collect();

        if !active_eth.is_empty() {
            let selected = detect_bridge_interface();
            assert!(!selected.is_empty());
            // With a live interface present, detection must pick one of them rather
            // than the hardcoded default. Comparing against the literal "eth0" was
            // wrong: on some hosts — GitHub Actions runners included — the live
            // interface is itself named eth0, so the old assertion failed even
            // though detection had worked.
            assert!(
                active_eth.contains(&selected),
                "detection must pick a live interface, not the hardcoded fallback: selected {selected}, live {active_eth:?}"
            );
        }
    }

    #[test]
    fn test_has_ip_works() {
        let output = Command::new("ip").args(["-o", "link", "show"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() < 2 { continue; }
            let iface = parts[1].trim().to_string();
            if iface == "lo" { continue; }
            let has_ip = has_ip_address(&iface);
            let check = Command::new("ip").args(["-4", "addr", "show", "dev", &iface]).output().map(|o| String::from_utf8_lossy(&o.stdout).contains("inet ")).unwrap_or(false);
            assert_eq!(has_ip, check, "has_ip mismatch for {}", iface);
        }
    }

    // ---- VDI freshness policy (deterministic, no VirtualBox required) ----

    fn stamp(secs: u64, size: u64) -> ImageStamp {
        ImageStamp { secs, size }
    }

    #[test]
    fn missing_vdi_requires_conversion() {
        assert!(needs_vdi_conversion(stamp(10, 100), false, None));
    }

    #[test]
    fn missing_stamp_requires_conversion() {
        assert!(needs_vdi_conversion(stamp(10, 100), true, None));
    }

    #[test]
    fn matching_stamp_does_not_require_conversion() {
        assert!(!needs_vdi_conversion(stamp(10, 100), true, Some(stamp(10, 100))));
    }

    #[test]
    fn changed_mtime_requires_conversion() {
        assert!(needs_vdi_conversion(stamp(30, 100), true, Some(stamp(10, 100))));
    }

    #[test]
    fn changed_size_requires_conversion() {
        assert!(needs_vdi_conversion(stamp(10, 200), true, Some(stamp(10, 100))));
    }

    #[test]
    fn missing_raw_image_is_a_clear_error() {
        let dir = unique_temp_dir("missing-img");
        let err = image_stamp(&dir.join("does-not-exist.img")).unwrap_err();
        let msg = format!("{:#}", err);
        assert!(msg.contains("not found"), "unexpected error: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conversion_reports_missing_raw_image_through_ensure_path() {
        // ensure_vdi_current must fail on a missing IMG before ever invoking
        // VBoxManage/Raw VDI logic (Case D).
        let dir = unique_temp_dir("ensure-missing-img");
        let vmcfg = VmConfig {
            name: "NeoDOS-never-exists".into(),
            memory_mb: 512,
            cpus: 1,
            efi: true,
            disk_image: dir.join("missing.img"),
            disk_vdi: dir.join("missing.vdi"),
            serial_file: None,
            network: NetworkMode::None,
            resolution: Resolution::Default,
            headless: true,
            gdb: false,
            gdb_port: 1234,
            storage_mode: crate::vmm::StorageMode::Ahci,
            extra_disks: Vec::new(),
        };
        let err = ensure_vdi_current(&vmcfg).unwrap_err();
        assert!(format!("{:#}", err).contains("not found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "neodev-vbox-test-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn conversion_failure_propagates_source_dest_and_output() {
        let dir = unique_temp_dir("conv-fail");
        let raw = dir.join("disk_image.img");
        let vdi = dir.join("disk_image.vdi");
        std::fs::write(&raw, b"raw").unwrap();
        let script = dir.join("fake-VBoxManage");
        write_executable(&script, "#!/bin/sh\necho 'boom failure' >&2\nexit 3\n");

        let err = convert_to_vdi_with(&script, &raw, &vdi).unwrap_err();
        let msg = format!("{:#}", err);
        assert!(msg.contains("disk_image.img"), "source image missing from error: {msg}");
        assert!(msg.contains("disk_image.vdi"), "destination VDI missing from error: {msg}");
        assert!(msg.contains("boom failure"), "VBoxManage output missing from error: {msg}");
        assert!(msg.contains('3'), "exit status missing from error: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn conversion_preserves_paths_with_spaces() {
        let dir = unique_temp_dir("spaces");
        let spaced = dir.join("neo dev dir");
        std::fs::create_dir_all(&spaced).unwrap();
        let raw = spaced.join("disk image.img");
        let vdi = spaced.join("disk image.vdi");
        std::fs::write(&raw, b"raw").unwrap();

        let script = dir.join("fake-VBoxManage");
        let log = dir.join("args.log");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n: > \"$3\"\nexit 0\n",
            log.display()
        );
        write_executable(&script, &body);

        convert_to_vdi_with(&script, &raw, &vdi).unwrap();
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(logged.contains(&*raw.to_string_lossy()), "raw path lost: {logged}");
        assert!(logged.contains(&*vdi.to_string_lossy()), "vdi path lost: {logged}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires a VirtualBox installation with VBoxManage in PATH"]
    fn converts_raw_image_with_real_vboxmanage() {
        let dir = unique_temp_dir("real-vbox");
        let raw = dir.join("disk_image.img");
        // convertfromraw requires a size that is a multiple of 512 bytes.
        std::fs::write(&raw, vec![0u8; 1024 * 1024]).unwrap();
        let vdi = dir.join("disk_image.vdi");
        convert_to_vdi(&raw, &vdi).unwrap();
        assert!(vdi.exists(), "VDI was not created by VBoxManage");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
