//! New-disk format test through the real `neodisk` binary (#1114).
//!
//! Boots with a second AHCI disk and a test hive that spawns
//! `neodisk.nxe /FORMATTEST`; the binary formats partition 1 as NE2 label NEW
//! and verifies it through the Storage read model.

use crate::config::Config;
use crate::discovery::Discovery;
use crate::image;
use crate::vmm;
use crate::vmm::{NetworkMode, VmConfig};
use anyhow::{bail, Context, Result};
use colored::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MARKER: &str = "[NEODISK] FORMATTEST PASS";
const FAIL: &str = "[NEODISK] FORMATTEST FAIL";

pub fn run(cfg: &Config, disc: &Discovery, timeout_secs: u64, backend: Option<&str>) -> Result<()> {
    if backend.unwrap_or("qemu") != "qemu" {
        bail!("neodisk-test requires the qemu backend");
    }
    println!("{} Neodisk new-disk format test", "[*]".bold().cyan());
    build_image(cfg, disc)?;

    let boot = cfg.neodos_root.join("disk_image.img");
    let extra = PathBuf::from("/tmp/neodisk-new.img");
    std::fs::copy(&boot, &extra).context("copying the second disk image")?;
    // Keep the extra disk a distinct file; the guest sees it as Harddisk1.
    let serial = PathBuf::from("/tmp/neodisk-format.log");
    let _ = std::fs::remove_file(&serial);
    let vmcfg = VmConfig {
        name: "NeoDOS-neodisk".into(),
        memory_mb: cfg.vm_memory_mb,
        cpus: 1,
        efi: true,
        disk_image: boot,
        disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
        serial_file: Some(serial.clone()),
        network: NetworkMode::None,
        resolution: cfg.vm_resolution,
        headless: true,
        gdb: false,
        gdb_port: 1234,
        storage_mode: vmm::StorageMode::Ahci,
        extra_disks: vec![extra],
    };
    let backend_impl = vmm::create_backend("qemu")?;
    backend_impl.check_prerequisites(cfg)?;
    let mut instance = backend_impl.start_headless(cfg, &vmcfg)?;
    let timeout = Duration::from_secs(timeout_secs);
    let deadline = Instant::now() + timeout;
    let mut monitor = crate::automation::create_serial_monitor(&serial);
    let mut text = String::new();
    let ok = loop {
        if let Ok(data) = monitor.read_new() {
            text.push_str(&data);
            if text.contains(MARKER) { break true; }
            if text.contains(FAIL) { break false; }
        }
        if Instant::now() >= deadline { break false; }
        std::thread::sleep(Duration::from_millis(100));
    };
    let kill = instance.kill();
    let mut failure: Option<anyhow::Error> = None;
    if !ok {
        failure = Some(anyhow::anyhow!(
            "neodisk format test failed or timed out:\n{}",
            tail(&text)
        ));
    }
    if let Err(kill_err) = kill {
        let stop_err = kill_err.context("failed to stop VM after neodisk format test");
        failure = Some(match failure {
            Some(previous) => previous.context(format!("also: {stop_err:#}")),
            None => stop_err,
        });
    }
    if let Some(err) = failure {
        return Err(err);
    }
    println!("  {} Partition 1 formatted as NE2/NEW via neodisk", "[✓]".bold().green());
    println!("{} NEODISK FORMAT PASS", "[✓]".bold().green());
    Ok(())
}

fn build_image(cfg: &Config, disc: &Discovery) -> Result<()> {
    let _backup = image::generate_neodisk_hive(cfg)?;
    let result = (|| -> Result<()> {
        let (esp_size, neodos_size, blocks) = crate::resolve_image_sizes(cfg, None, None, None);
        let mut image_cfg = cfg.clone();
        image_cfg.esp_size_mb = esp_size;
        image_cfg.neodos_size_mb = neodos_size;
        let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");
        image::build_ne2_image(&image_cfg, disc, &fs_image, "NEODOS", blocks, true)?;
        let esp = image::create_esp_image(&image_cfg)?;
        image::create_gpt_image(&image_cfg, &esp, &fs_image, &cfg.neodos_root.join("disk_image.img"))?;
        let _ = std::fs::remove_file(&esp);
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

fn tail(text: &str) -> String {
    let mut start = text.len().saturating_sub(1200);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}
