use crate::config::{Config, Resolution};
use crate::vmm::{HypervisorBackend, NetworkMode, StorageMode, VmConfig, VmExit, VmInstance, VmStatus};
use anyhow::{Context, Result};
use colored::*;
use std::path::Path;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct QemuBackend;

struct QemuInstance {
    child: Child,
    #[allow(dead_code)]
    serial_file: Option<std::path::PathBuf>,
    diagnostic_socket: Option<std::path::PathBuf>,
}

impl Drop for QemuInstance {
    fn drop(&mut self) {
        if let Some(path) = &self.diagnostic_socket {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Strip HMP readline escape/echo artefacts while keeping every register line.
fn clean_hmp_output(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ch.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                Some(_) => { chars.next(); }
                None => {}
            }
        } else if c == '\u{8}' {
            out.pop();
        } else if c == '\r' {
            // Ignore CR; HMP terminates lines with CRLF.
        } else if c == '\n' || c == '\t' || c >= ' ' {
            out.push(c);
        }
    }
    out
}

impl VmInstance for QemuInstance {
    fn serial_path(&self) -> Option<&Path> { self.serial_file.as_deref() }
    fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<VmExit>> {
        use std::os::unix::process::ExitStatusExt;
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait()? {
                Some(status) => {
                    return Ok(Some(match status.code() {
                        Some(code) => VmExit::Exited(code),
                        None => match status.signal() {
                            Some(sig) => VmExit::Signaled(sig),
                            None => VmExit::StoppedUnknown,
                        },
                    }));
                }
                None => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(None);
                    }
                    let step = (deadline - now).min(Duration::from_millis(100));
                    std::thread::sleep(step);
                }
            }
        }
    }
    fn kill(&mut self) -> Result<()> {
        if self
            .child
            .try_wait()
            .context("Failed to check QEMU process state")?
            .is_some()
        {
            return Ok(());
        }
        if let Err(kill_err) = self.child.kill() {
            // The process may have exited between try_wait() and kill().
            if self
                .child
                .try_wait()
                .context("Failed to re-check QEMU process state")?
                .is_some()
            {
                return Ok(());
            }
            return Err(kill_err).context("Failed to kill QEMU process");
        }
        self.child
            .wait()
            .context("Failed to reap QEMU process after kill")?;
        Ok(())
    }
    fn pid(&self) -> Option<u32> { Some(self.child.id()) }
    fn capture_diagnostics(&self) -> Result<String> {
        let path = self.diagnostic_socket.as_ref()
            .context("QEMU diagnostic monitor socket not configured")?;
        let mut stream = UnixStream::connect(path)
            .with_context(|| format!("connect QEMU diagnostic monitor {}", path.display()))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.set_read_timeout(Some(Duration::from_millis(400)))?;
        stream.write_all(b"info cpus\n")?;
        std::thread::sleep(Duration::from_millis(150));
        stream.write_all(b"info registers -a\n")?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                Err(e) => return Err(e).context("read QEMU diagnostic monitor"),
            }
        }
        let cleaned = clean_hmp_output(&String::from_utf8_lossy(&raw));
        Ok(cleaned.trim().to_string())
    }
}

impl HypervisorBackend for QemuBackend {
    fn name(&self) -> &str { "qemu" }

    fn check_prerequisites(&self, cfg: &Config) -> Result<()> {
        if which("qemu-system-x86_64").is_none() { anyhow::bail!("qemu-system-x86_64 not found. Install QEMU (qemu-kvm / qemu-system-x86)"); }
        if !cfg.ovmf_code.exists() { anyhow::bail!("OVMF_CODE not found at {}. Install OVMF (edk2-ovmf / ovmf)", cfg.ovmf_code.display()); }
        if !cfg.ovmf_vars_template.exists() { anyhow::bail!("OVMF_VARS template not found at {}. Install OVMF", cfg.ovmf_vars_template.display()); }
        Ok(())
    }

    fn ensure_vm(&self, _cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        if !vmcfg.disk_image.exists() { anyhow::bail!("Disk image not found: {}\nRun 'neodev build --image' first", vmcfg.disk_image.display()); }
        Ok(())
    }

    fn delete_vm(&self, _cfg: &Config, _vmcfg: &VmConfig) -> Result<()> { Ok(()) }

    fn run(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<()> {
        let start = Instant::now();
        println!("{} NeoDOS QEMU Session", "[*]".bold().cyan());
        println!();

        let mut cmd = Command::new("qemu-system-x86_64");
        let kvm = cfg.qemu_kvm;
        let accel = if kvm && Path::new("/dev/kvm").exists() { "kvm" } else {
            if kvm { eprintln!("  {} KVM requested but /dev/kvm not available; using TCG", "[!]".bold().yellow()); }
            "tcg"
        };
        println!("  QEMU accelerator: {}", accel);
        cmd.args(["-machine", &format!("q35,accel={}", accel)]);
        cmd.args(["-smp", &vmcfg.cpus.to_string()]);
        // Expose SMEP/SMAP/NX so the kernel's NEODOS-09 hardening (#639) is
        // exercised: KVM can pass the host CPU through, TCG needs a model that
        // advertises the features. The 1-vCPU stall was a kernel network-lock
        // deadlock (NeoDOS #917), fixed in the kernel, so TCG keeps Skylake.
        let cpu_env = std::env::var("NEODOS_QEMU_CPU")
            .ok()
            .filter(|value| !value.is_empty());
        let cpu = select_cpu_model(accel == "tcg", cpu_env.as_deref());
        cmd.args(["-cpu", cpu]);
        println!("  QEMU CPUs:    {}", vmcfg.cpus);
        println!("  QEMU CPU:     {}", cpu);
        let display = display_args(vmcfg.resolution);
        if !display.is_empty() { cmd.args(&display); }
        println!("  QEMU Display: {}", vmcfg.resolution);
        cmd.args(["-monitor", "telnet:127.0.0.1:4444,server,nowait"]);
        cmd.args(["-monitor", "tcp:127.0.0.1:4445,server,nowait"]);
        println!("  QEMU Monitor: localhost:4444");
        println!("  Automation:   localhost:4445");

        if vmcfg.gdb { cmd.args(["-gdb", &format!("tcp::{}", vmcfg.gdb_port)]); println!("  GDB:          localhost:{} (use 'gdb -x .gdbinit')", vmcfg.gdb_port); }
        if vmcfg.headless { cmd.args(["-display", "none"]); }

        let ovmf_vars = if cfg.qemu_bdm {
            let persistent = cfg.neodos_root.join("OVMF_VARS.fd");
            if !persistent.exists() { std::fs::copy(&cfg.ovmf_vars_template, &persistent)?; println!("  Created persistent OVMF_VARS: {}", persistent.display()); }
            println!("  BDM mode: preserving OVMF_VARS");
            persistent
        } else {
            let tmp = std::path::PathBuf::from(format!("/tmp/OVMF_VARS_{}.fd", std::process::id()));
            std::fs::copy(&cfg.ovmf_vars_template, &tmp)?; tmp
        };

        cmd.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", cfg.ovmf_code.display()),
                  "-drive", &format!("if=pflash,format=raw,file={}", ovmf_vars.display())]);

        let disk_image = &vmcfg.disk_image;
        match vmcfg.storage_mode {
            StorageMode::Ahci => { cmd.args(["-device", "ahci,id=ahci", "-drive", &format!("if=none,format=raw,file={},id=mydisk", disk_image.display()), "-device", "ide-hd,drive=mydisk,bus=ahci.0"]); println!("  Storage: AHCI Mode"); }
            StorageMode::Ata => { cmd.args(["-drive", &format!("format=raw,file={},index=0,media=disk", disk_image.display())]); println!("  Storage: ATA/IDE Mode"); }
            StorageMode::Nvme => { cmd.args(["-drive", &format!("if=none,format=raw,file={},id=nvm", disk_image.display()), "-device", "nvme,serial=deadbeef,drive=nvm"]); println!("  Storage: NVMe Mode"); }
            StorageMode::Virtio => { cmd.args(["-drive", &format!("if=none,format=raw,file={},id=virtioblk", disk_image.display()), "-device", "virtio-blk-pci,disable-legacy=on,drive=virtioblk"]); println!("  Storage: VirtIO Block Mode"); }
        }
        for (i, extra) in vmcfg.extra_disks.iter().enumerate() {
            let id = format!("extra{i}");
            cmd.args(["-drive", &format!("if=none,format=raw,file={},id={id}", extra.display())]);
            match vmcfg.storage_mode {
                StorageMode::Ahci => { cmd.args(["-device", &format!("ide-hd,drive={id},bus=ahci.1")]); }
                StorageMode::Nvme => { cmd.args(["-device", &format!("nvme,serial=extra{i},drive={id}")]); }
                StorageMode::Virtio => { cmd.args(["-device", &format!("virtio-blk-pci,disable-legacy=on,drive={id}")]); }
                StorageMode::Ata => { cmd.args(["-device", &format!("ide-hd,drive={id}")]); }
            }
        }

        match vmcfg.network {
            NetworkMode::User => { cmd.args(["-netdev", "user,id=net0,net=10.0.1.0/24,dhcpstart=10.0.1.80,host=10.0.1.1", "-device", "e1000,netdev=net0"]); println!("  Network: user-mode (SLiRP)"); }
            NetworkMode::Bridged => {
                let bridge_name = std::env::var("NEODOS_BRIDGE").unwrap_or_else(|_| "neodos0".into());
                if Path::new("/dev/net/tun").exists() { cmd.args(["-netdev", "tap,id=net0,ifname=tap0,script=no", "-device", "e1000,netdev=net0"]); println!("  Network: TAP (tap0)"); }
                else { cmd.args(["-netdev", &format!("bridge,id=net0,br={}", bridge_name), "-device", "e1000,netdev=net0"]); println!("  Network: bridge ({})", bridge_name); }
            }
            NetworkMode::None => { println!("  Network: disabled"); }
        }

        cmd.args(["-m", &format!("{}M", vmcfg.memory_mb)]);

        // ── DIAGNOSTIC: capture CPU exceptions and reset events ──
        // -d int         : log all CPU exceptions to stderr
        // -d cpu_reset   : log CPU reset events
        // -no-reboot     : do NOT reboot on triple fault — halt instead
        //                  (allows serial log to capture the last exception)
        cmd.args(["-d", "int,cpu_reset"]);
        cmd.args(["-no-reboot"]);

        if let Some(ref serial_file) = vmcfg.serial_file { cmd.args(["-serial", &format!("file:{}", serial_file.display())]); }
        else { cmd.arg("-serial").arg("stdio"); }

        println!(); println!("{}", "==========================================".bold());
        println!("{}", "Launching QEMU...".bold());
        if !vmcfg.headless { println!("{}", "Close the QEMU window to exit".bold()); }
        println!("{}", "==========================================".bold()); println!();

        let output_log = cfg.neodos_root.join("qemu_output.log");
        let log_file = std::fs::File::create(&output_log)?;
        cmd.stdout(Stdio::from(log_file.try_clone()?)).stderr(Stdio::from(log_file)).stdin(Stdio::inherit());

        let mut child = cmd.spawn().context("Failed to launch QEMU")?;
        let exit_status = child.wait()?;
        if !cfg.qemu_bdm { let _ = std::fs::remove_file(&ovmf_vars); }

        println!(); println!("{} QEMU stopped (exit code: {})", "[*]".bold().cyan(), exit_status);
        println!("  Duration: {:.1}s", start.elapsed().as_secs_f64());
        println!("  Output saved to: {}", output_log.display());
        if !exit_status.success() { eprintln!("  {} QEMU exited with non-zero status", "[!]".bold().yellow()); }
        Ok(())
    }

    fn start_headless(&self, cfg: &Config, vmcfg: &VmConfig) -> Result<Box<dyn VmInstance>> {
        let mut cmd = Command::new("qemu-system-x86_64");
        let accel = if cfg.qemu_kvm && Path::new("/dev/kvm").exists() { "kvm" } else { "tcg" };
        cmd.args(["-machine", &format!("q35,accel={}", accel)]);
        cmd.args(["-smp", &vmcfg.cpus.to_string()]);
        // Same CPU model as the interactive run: SMEP/SMAP must be testable.
        let cpu_env = std::env::var("NEODOS_QEMU_CPU")
            .ok()
            .filter(|value| !value.is_empty());
        let cpu = select_cpu_model(accel == "tcg", cpu_env.as_deref());
        cmd.args(["-cpu", cpu]);
        println!("  QEMU CPU:     {}", cpu);
        let display = display_args(vmcfg.resolution);
        if !display.is_empty() { cmd.args(&display); }
        println!("  QEMU Display: {}", vmcfg.resolution);
        cmd.args(["-monitor", "telnet:127.0.0.1:4446,server,nowait"]);
        cmd.args(["-monitor", "tcp:127.0.0.1:4445,server,nowait"]);
        cmd.args(["-display", "none", "-no-reboot"]);

        let ovmf_vars = format!("/tmp/OVMF_VARS_test_{}.fd", std::process::id());
        std::fs::copy(&cfg.ovmf_vars_template, &ovmf_vars)?;
        cmd.args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", cfg.ovmf_code.display()),
                  "-drive", &format!("if=pflash,format=raw,file={}", ovmf_vars)]);

        let disk_image = &vmcfg.disk_image;
        match vmcfg.storage_mode {
            StorageMode::Ahci => { cmd.args(["-device", "ahci,id=ahci", "-drive", &format!("if=none,format=raw,file={},id=mydisk", disk_image.display()), "-device", "ide-hd,drive=mydisk,bus=ahci.0"]); }
            StorageMode::Nvme => { cmd.args(["-drive", &format!("if=none,format=raw,file={},id=nvm", disk_image.display()), "-device", "nvme,serial=deadbeef,drive=nvm"]); }
            StorageMode::Virtio => { cmd.args(["-drive", &format!("if=none,format=raw,file={},id=virtioblk", disk_image.display()), "-device", "virtio-blk-pci,disable-modern=on,drive=virtioblk"]); }
            _ => { cmd.args(["-drive", &format!("format=raw,file={},index=0,media=disk", disk_image.display())]); }
        }
        for (i, extra) in vmcfg.extra_disks.iter().enumerate() {
            let id = format!("extra{i}");
            cmd.args(["-drive", &format!("if=none,format=raw,file={},id={id}", extra.display())]);
            match vmcfg.storage_mode {
                StorageMode::Ahci => { cmd.args(["-device", &format!("ide-hd,drive={id},bus=ahci.1")]); }
                StorageMode::Nvme => { cmd.args(["-device", &format!("nvme,serial=extra{i},drive={id}")]); }
                StorageMode::Virtio => { cmd.args(["-device", &format!("virtio-blk-pci,disable-modern=on,drive={id}")]); }
                StorageMode::Ata => { cmd.args(["-device", &format!("ide-hd,drive={id}")]); }
            }
        }

        cmd.args(["-netdev", "user,id=net0,net=10.0.1.0/24,dhcpstart=10.0.1.80,host=10.0.1.1", "-device", "e1000,netdev=net0",
                  "-m", &format!("{}M", vmcfg.memory_mb)]);
        // Exception/reset tracing is opt-in for headless tests: `-d int` writes
        // one record per hardware interrupt (hundreds of MB per run) and its
        // host I/O perturbs TCG timing on 1 vCPU (#917). Interactive runs keep
        // it for diagnostics.
        if qemu_test_debug_enabled() {
            cmd.args(["-d", "int,cpu_reset"]);
        }
        cmd.args(["-no-reboot"]);
        if let Some(ref serial_file) = vmcfg.serial_file { cmd.args(["-serial", &format!("file:{}", serial_file.display())]); }

        let unique = vmcfg.serial_file.as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("run");
        let diag_socket = std::path::PathBuf::from(format!(
            "/tmp/neodev-qmon-{}-{}.sock", std::process::id(), unique));
        let _ = std::fs::remove_file(&diag_socket);
        cmd.args(["-monitor", &format!("unix:{},server,nowait", diag_socket.display())]);
        let stderr_path = format!("/tmp/neodos-qemu-{}-{}.stderr.log", std::process::id(), unique);
        let stderr_file = std::fs::File::create(&stderr_path)
            .context("Failed to create QEMU test stderr log")?;
        let child = cmd.stdout(Stdio::null()).stderr(Stdio::from(stderr_file)).spawn().context("Failed to start QEMU")?;
        Ok(Box::new(QemuInstance {
            child,
            serial_file: vmcfg.serial_file.clone(),
            diagnostic_socket: Some(diag_socket),
        }))
    }

    fn stop(&self, _cfg: &Config, _vmcfg: &VmConfig) -> Result<()> {
        let _ = Command::new("pkill").args(["-f", "qemu-system-x86_64.*NeoDOS"]).status();
        if let Ok(mut stream) = std::net::TcpStream::connect_timeout(&"127.0.0.1:4444".parse().unwrap(), Duration::from_secs(2)) {
            use std::io::Write; let _ = stream.write_all(b"quit\n");
        }
        let _ = Command::new("pkill").args(["-f", "qemu-system-x86_64"]).status();
        Ok(())
    }

    fn reset(&self, _cfg: &Config, _vmcfg: &VmConfig) -> Result<()> {
        // Interactive runs expose HMP on 4444; headless runs use 4446.
        for port in [4446, 4444] {
            if let Ok(mut stream) = std::net::TcpStream::connect_timeout(
                &format!("127.0.0.1:{port}").parse().unwrap(),
                Duration::from_secs(2),
            ) {
                use std::io::Write;
                let _ = stream.write_all(b"system_reset\n");
                println!("  Reset command sent via QEMU monitor :{port}");
                return Ok(());
            }
        }
        anyhow::bail!("Cannot reset: QEMU monitor not reachable on :4446/:4444");
    }

    fn status(&self, _cfg: &Config, _vmcfg: &VmConfig) -> Result<VmStatus> {
        match Command::new("pgrep").args(["-f", "qemu-system-x86_64"]).output().ok() {
            Some(o) if o.status.success() => Ok(VmStatus::Running),
            _ => Ok(VmStatus::Stopped),
        }
    }
}

fn which(cmd: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        for dir in std::env::split_paths(&paths) { let full = dir.join(cmd); if full.is_file() { return Some(full); } }
        None
    })
}

/// Build the QEMU display arguments for a resolution policy.
///
/// `Fixed` uses a std VGA device with EDID advertising the requested preferred
/// mode (OVMF/GOP adopts it). `Disabled` omits the VGA device entirely so the
/// firmware exposes no GOP (`-vga none`). `Default` adds nothing and keeps
/// QEMU's normal default display.
pub(crate) fn display_args(resolution: Resolution) -> Vec<String> {
    match resolution {
        Resolution::Default => Vec::new(),
        Resolution::Disabled => vec!["-vga".into(), "none".into()],
        Resolution::Fixed { width, height } => vec![
            "-vga".into(),
            "none".into(),
            "-device".into(),
            format!("VGA,edid=on,xres={width},yres={height}"),
        ],
    }
}

/// Pick the QEMU `-cpu` model.
///
/// An explicit user choice (`NEODOS_QEMU_CPU`) always wins. Otherwise KVM
/// passes the host CPU through, while TCG uses a model that advertises
/// SMEP/SMAP/NX. TCG keeps `Skylake-Client` at every CPU count: the former
/// 1-vCPU stall was a kernel network-lock deadlock (NeoDOS #917), fixed in the
/// kernel, so falling back to `qemu64` would only hide the hardening features.
pub(crate) fn select_cpu_model(accel_is_tcg: bool, explicit: Option<&str>) -> &str {
    if let Some(cpu) = explicit {
        return cpu;
    }
    if accel_is_tcg {
        "Skylake-Client"
    } else {
        "host"
    }
}

/// Parse a boolean-ish environment flag (`1`/`true`, case-insensitive).
fn env_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true")
    )
}

/// Whether headless test runs should keep QEMU's `-d int,cpu_reset` tracing.
fn qemu_test_debug_enabled() -> bool {
    env_flag(std::env::var("NEODOS_QEMU_TEST_DEBUG").ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::{clean_hmp_output, display_args, env_flag, select_cpu_model, QemuInstance};
    use crate::config::Resolution;
    use crate::vmm::VmInstance;
    use std::process::Command;
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn kill_accepts_already_exited_child() {
        let child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let mut instance = QemuInstance {
            child,
            serial_file: None,
            diagnostic_socket: None,
        };
        instance.kill().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn kill_terminates_and_reaps_running_child() {
        let child = Command::new("sh").args(["-c", "sleep 30"]).spawn().unwrap();
        let mut instance = QemuInstance {
            child,
            serial_file: None,
            diagnostic_socket: None,
        };
        instance.kill().unwrap();
    }

    #[test]
    fn tcg_uses_skylake() {
        assert_eq!(select_cpu_model(true, None), "Skylake-Client");
    }

    #[test]
    fn kvm_uses_host_cpu() {
        assert_eq!(select_cpu_model(false, None), "host");
    }

    #[test]
    fn explicit_override_wins() {
        assert_eq!(select_cpu_model(true, Some("qemu64")), "qemu64");
        assert_eq!(select_cpu_model(false, Some("EPYC")), "EPYC");
    }

    #[test]
    fn display_args_map_resolution_policy() {
        assert!(display_args(Resolution::Default).is_empty());
        assert_eq!(display_args(Resolution::Disabled), vec!["-vga", "none"]);
        assert_eq!(
            display_args(Resolution::Fixed { width: 1024, height: 768 }),
            vec!["-vga", "none", "-device", "VGA,edid=on,xres=1024,yres=768"]
        );
    }

    #[test]
    fn test_debug_env_flag_is_opt_in() {
        assert!(!env_flag(None));
        assert!(!env_flag(Some("")));
        assert!(!env_flag(Some("0")));
        assert!(!env_flag(Some("false")));
        assert!(env_flag(Some("1")));
        assert!(env_flag(Some("TRUE")));
        assert!(env_flag(Some(" true ")));
    }
    #[test]
    fn hmp_capture_preserves_every_vcpu_registers() {
        let raw = "(qemu) \u{1b}[K\u{1b}[Dinfo registers -a\r\nCPU#0\r\nRAX=0000000000000001\r\nCPU#7\r\nRIP=0000000000401234\r\n(qemu) ";
        let clean = clean_hmp_output(raw);
        assert!(clean.contains("CPU#0"));
        assert!(clean.contains("CPU#7"));
        assert!(clean.contains("RIP=0000000000401234"));
        assert!(!clean.contains('\u{1b}'));
    }

}
