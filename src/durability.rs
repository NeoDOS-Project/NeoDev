//! QEMU reset/remount durability test (#975).
//!
//! Builds an image whose test hive enables the `DURABILITY` cmdtest probe.
//! First boot writes and flushes `C:\DURA.TXT`; the VM is killed (power loss),
//! then a second boot verifies the content and runs deep fsck before printing
//! `[DURABILITY] PASS`.

use crate::config::Config;
use crate::discovery::Discovery;
use crate::image;
use crate::vmm;
use crate::vmm::{NetworkMode, VmConfig};
use anyhow::{bail, Context, Result};
use colored::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const READY: &str = "[DURABILITY] READY";
const PASS: &str = "[DURABILITY] PASS";
const FAIL: &str = "[DURABILITY] FAIL";

pub fn run(
    cfg: &Config,
    disc: &Discovery,
    storage_str: &str,
    timeout_secs: u64,
    backend: Option<&str>,
    _keep_disk: bool,
) -> Result<()> {
    let backend_name = backend.unwrap_or("qemu");
    if backend_name != "qemu" {
        bail!("durability requires the qemu backend");
    }
    let storage = match storage_str {
        "ahci" => vmm::StorageMode::Ahci,
        "nvme" => vmm::StorageMode::Nvme,
        other => bail!("durability supports ahci or nvme, got '{other}'"),
    };
    let disk = cfg.neodos_root.join("disk_image.img");

    println!("{} Durability test (#975)", "[*]".bold().cyan());
    println!("  Storage: {}", storage_str);
    println!("  Timeout: {}s", timeout_secs);
    build_image(cfg, disc)?;

    let backend_impl = vmm::create_backend("qemu")?;
    backend_impl.check_prerequisites(cfg)?;
    let timeout = Duration::from_secs(timeout_secs);
    let mut vmcfg = VmConfig {
        name: "NeoDOS-durability".into(),
        memory_mb: cfg.vm_memory_mb,
        // The two-boot reset test is deterministic on one CPU; the SMP boot
        // path has independent flakiness (#490) unrelated to durability.
        cpus: 1,
        efi: true,
        disk_image: disk,
        disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
        serial_file: None,
        network: NetworkMode::None,
        resolution: cfg.vm_resolution,
        headless: true,
        gdb: false,
        gdb_port: 1234,
        storage_mode: storage,
        extra_disks: Vec::new(),
    };

    // First boot: write + flush, then SIGKILL to model a power loss.
    let serial1 = PathBuf::from("/tmp/neodos_durability.1.log");
    let _ = std::fs::remove_file(&serial1);
    vmcfg.serial_file = Some(serial1.clone());
    let mut instance = backend_impl.start_headless(cfg, &vmcfg)?;
    let ready = wait_marker(&serial1, READY, timeout);
    let kill = instance.kill();
    match (ready, kill) {
        (Ok(()), Ok(())) => {}
        (Err(e), Ok(())) => {
            return Err(e.context("first boot did not reach DURABILITY READY"));
        }
        (Ok(()), Err(kill_err)) => {
            return Err(kill_err.context("failed to stop first-boot VM after readiness"));
        }
        (Err(e), Err(kill_err)) => {
            return Err(e.context(format!(
                "first boot did not reach DURABILITY READY; also failed to stop VM: {kill_err:#}"
            )));
        }
    }
    println!("  {} File written and flushed", "[✓]".bold().green());
    std::thread::sleep(Duration::from_secs(2));

    // Second boot: verify content + deep fsck.
    let serial2 = PathBuf::from("/tmp/neodos_durability.2.log");
    let _ = std::fs::remove_file(&serial2);
    vmcfg.serial_file = Some(serial2.clone());
    let mut instance = backend_impl.start_headless(cfg, &vmcfg)?;
    let outcome = wait_marker(&serial2, PASS, timeout);
    let text = std::fs::read_to_string(&serial2).unwrap_or_default();
    let kill = instance.kill();

    let mut failure: Option<anyhow::Error> = None;
    if text.contains(FAIL) {
        failure = Some(anyhow::anyhow!(
            "durability probe failed after reset: {}",
            tail(&text)
        ));
    }
    if let Err(kill_err) = kill {
        let stop_err = kill_err.context("failed to stop second-boot VM after durability test");
        failure = Some(match failure {
            Some(previous) => previous.context(format!("also: {stop_err:#}")),
            None => stop_err,
        });
    }
    if let Some(err) = failure {
        return Err(err);
    }
    outcome.context("second boot did not reach DURABILITY PASS")?;
    println!("  {} Content + deep fsck survived the reset", "[✓]".bold().green());
    println!("{} DURABILITY PASS ({})", "[✓]".bold().green(), storage_str);
    Ok(())
}

fn build_image(cfg: &Config, disc: &Discovery) -> Result<()> {
    println!("  {} Rebuilding image with the durability hive", "[*]".bold().cyan());
    let _backup = image::generate_durability_hive(cfg)?;
    let result = (|| -> Result<()> {
        let (esp_size, neodos_size, blocks) = crate::resolve_image_sizes(cfg, None, None, None);
        let mut image_cfg = cfg.clone();
        image_cfg.esp_size_mb = esp_size;
        image_cfg.neodos_size_mb = neodos_size;
        let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");
        image::build_ne2_image(&image_cfg, disc, &fs_image, "NEODOS", blocks, true)?;
        let esp_image = image::create_esp_image(&image_cfg)?;
        image::create_gpt_image(
            &image_cfg,
            &esp_image,
            &fs_image,
            &cfg.neodos_root.join("disk_image.img"),
        )?;
        let _ = std::fs::remove_file(&esp_image);
        Ok(())
    })();
    let restore = image::restore_hive(cfg);
    match (result, restore) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(e)) => Err(e),
        (Err(e), Ok(())) => Err(e),
        (Err(build_err), Err(restore_err)) => Err(build_err.context(format!(
            "also failed to restore the system hive: {restore_err:#}"
        ))),
    }
}

fn wait_marker(path: &std::path::Path, marker: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut monitor = crate::automation::create_serial_monitor(path);
    let mut seen = String::new();
    while Instant::now() < deadline {
        if let Ok(data) = monitor.read_new() {
            seen.push_str(&data);
            if seen.contains(marker) {
                return Ok(());
            }
            if seen.contains(FAIL) {
                bail!("durability probe failed: {}", tail(&seen));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("marker '{marker}' not seen within {:?}: {}", timeout, tail(&seen))
}

fn tail(text: &str) -> String {
    let start = text.len().saturating_sub(800);
    text[start..].to_string()
}
