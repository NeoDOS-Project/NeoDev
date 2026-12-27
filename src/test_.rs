use crate::config::Config;
use crate::discovery::Discovery;
use crate::image;
use crate::vmm;
use crate::vmm::{NetworkMode, StorageMode, VmConfig};
use anyhow::Result;
use colored::*;
use std::time::{Duration, Instant};

static SERIAL_LOG: &str = "/tmp/neodos_serial.log";

pub struct TestOptions {
    pub storage: StorageMode,
    pub iterations: u32,
    pub timeout: u64,
    pub backend: String,
    /// How many times to retry an iteration that stalls (no serial progress)
    /// before reporting it as failed. VM boot/network stalls are emulator
    /// timing artefacts; a deterministic assertion failure is not retried.
    pub stall_retries: u32,
    /// Rebuild `disk_image.img` from the build artifacts before every
    /// iteration. Tests mount the volume read-write and leave it mutated (and
    /// dirty after a panic), so reusing the disk made runs order-dependent and
    /// turned a single bad boot into a cascade of unrelated failures.
    pub fresh_disk: bool,
}

pub struct TestResult {
    pub kernel_tests_passed: bool,
    pub kernel_count: Option<u32>,
    pub kernel_failed_count: Option<u32>,
    pub kernel_failed_tests: Vec<String>,
    pub command_tests_passed: bool,
    pub shell_tests_passed: bool,
    pub panics: Vec<String>,
}

pub fn run_tests(cfg: &Config, disc: &Discovery, opts: &TestOptions) -> Result<TestResult> {
    println!("{} NeoDOS Test Runner", "[*]".bold().cyan());
    println!("  Backend: {}", opts.backend);
    println!();

    for iter in 1..=opts.iterations {
        if opts.iterations > 1 {
            println!("{} Iteration {}/{}", "[*]".bold().cyan(), iter, opts.iterations);
        }
        let mut retry = 0u32;
        loop {
            if opts.fresh_disk {
                refresh_disk_image(cfg, disc)?;
            }
            let result = run_single_test(cfg, opts)?;
            if retry < opts.stall_retries && is_stall(&result) {
                retry += 1;
                println!(
                    "{} Iteration {} stalled; retry {}/{}",
                    "[!]".bold().yellow(),
                    iter,
                    retry,
                    opts.stall_retries
                );
                continue;
            }
            if iter < opts.iterations { println!(); }
            if iter == opts.iterations || !result.kernel_tests_passed { return Ok(result); }
            break;
        }
    }
    unreachable!()
}

/// A stall (no serial progress) is an emulator-timing artefact, not a test
/// assertion: retrying a fresh boot is safe. Any other failure is returned to
/// the caller unchanged.
fn is_stall(result: &TestResult) -> bool {
    result.panics.iter().any(|p| p.starts_with("STALL:"))
}

/// Rebuild the boot disk from the current build artifacts, with the test hive
/// enabled, so each run starts from the same pristine filesystem.
fn refresh_disk_image(cfg: &Config, disc: &Discovery) -> Result<()> {
    println!("{} Refreshing disk image from build artifacts...", "[*]".bold().cyan());
    let _backup = image::generate_test_hive(cfg, false)?;
    let result = (|| -> Result<()> {
        let (esp_size, neodos_size, blocks) = crate::resolve_image_sizes(cfg, None, None, None);
        let mut image_cfg = cfg.clone();
        image_cfg.esp_size_mb = esp_size;
        image_cfg.neodos_size_mb = neodos_size;
        let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");
        // `true` rebuilds the NEM drivers instead of packaging whatever stale
        // copies sit in data/nem_bin. A stale rtc.nem from September silently
        // made ob_set_datetime_rtc_write_acks the only failing test.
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
    image::restore_hive(cfg)?;
    result
}

fn run_single_test(cfg: &Config, opts: &TestOptions) -> Result<TestResult> {
    let start = Instant::now();
    let _ = std::fs::remove_file(SERIAL_LOG);

    let disk_image = cfg.neodos_root.join("disk_image.img");
    if !disk_image.exists() {
        anyhow::bail!("disk_image.img not found. Run 'neodev build --image' first.");
    }

    let backend = vmm::create_backend(&opts.backend)?;
    backend.check_prerequisites(cfg)?;

    let serial_path = std::path::PathBuf::from(SERIAL_LOG);
    let vmcfg = VmConfig {
        name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
        efi: true, disk_image: disk_image.clone(), disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
        serial_file: Some(serial_path), network: vmm::NetworkMode::User,
        resolution: cfg.vm_resolution,
        headless: true, gdb: false, gdb_port: 1234, storage_mode: opts.storage,
        extra_disks: Vec::new(),
    };

    let backend_ref: &dyn vmm::HypervisorBackend = backend.as_ref();
    let mut instance = backend_ref.start_headless(cfg, &vmcfg)
        .unwrap_or_else(|e| panic!("Failed to start headless VM (backend: {}): {}\n\
            Ensure the VM is properly created with 'neodev vm create --backend {}'", opts.backend, e, opts.backend));

    std::thread::sleep(Duration::from_secs(3));
    let result = wait_for_test_completion(&mut instance, opts.timeout)?;
    let _ = instance.kill();

    println!();
    print_test_result(&result, start.elapsed());
    Ok(result)
}

/// Abort a boot that stops producing serial output (hung scheduler/probe).
fn stall_timeout() -> Duration {
    let secs = std::env::var("NEODEV_STALL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(120);
    Duration::from_secs(secs.max(30))
}

/// Lines that indicate real boot progress; the netpump heartbeat repeats
/// forever and must not defeat stall detection.
fn meaningful_lines(lines: &[String]) -> usize {
    lines
        .iter()
        .filter(|line| !strip_ansi(line).contains("[NET] netpump"))
        .count()
}

fn wait_for_test_completion(instance: &mut Box<dyn vmm::VmInstance>, timeout_secs: u64) -> Result<TestResult> {
    let stall = stall_timeout();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut last_progress = Instant::now();
    let mut last_meaningful = 0usize;
    let mut stalled = false;
    let mut output_lines: Vec<String> = vec![];
    let mut pending = String::new();
    let mut last_serial_len = 0u64;
    while Instant::now() < deadline {
        if let Some(exit_code) = instance.wait_timeout(Duration::from_millis(100))? {
            flush_pending(&mut pending, &mut output_lines);
            let result = analyze_results(&output_lines)?;
            if result.kernel_count.is_some()
                || output_lines.join("\n").contains("ALL_TESTS_COMPLETE")
            {
                return Ok(result);
            }
            return Ok(TestResult {
                kernel_tests_passed: false,
                kernel_count: None,
                kernel_failed_count: None,
                kernel_failed_tests: vec![],
                command_tests_passed: false,
                shell_tests_passed: false,
                panics: vec![format!("VM exited early: code {}", exit_code)],
            });
        }
        append_serial(&mut pending, &mut output_lines, &mut last_serial_len);
        let meaningful = meaningful_lines(&output_lines);
        if meaningful > last_meaningful {
            last_meaningful = meaningful;
            last_progress = Instant::now();
        } else if last_progress.elapsed() > stall {
            stalled = true;
            break;
        }
        let full_text = output_lines.join("\n");
        if contains_any(&full_text, PANIC_MARKERS) {
            break;
        }
        if full_text.contains("ALL_TESTS_COMPLETE") {
            // Kernel tests are done; wait for the userland suites (cmdtest and
            // shtest). Their localized completion markers and the shell prompt
            // are reliable; "Shell detected!" is a host-side string and never
            // appears in the guest serial.
            while Instant::now() < deadline {
                // Both userland suites reported, or the shell is already up.
                if userland_suites_finished(&output_lines) {
                    break;
                }
                if instance.wait_timeout(Duration::from_millis(100))?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
                append_serial(&mut pending, &mut output_lines, &mut last_serial_len);
                let meaningful = meaningful_lines(&output_lines);
                if meaningful > last_meaningful {
                    last_meaningful = meaningful;
                    last_progress = Instant::now();
                } else if last_progress.elapsed() > stall {
                    stalled = true;
                    break;
                }
                if contains_any(&output_lines.join("\n"), PANIC_MARKERS) {
                    break;
                }
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    flush_pending(&mut pending, &mut output_lines);
    let mut result = analyze_results(&output_lines)?;
    if stalled {
        result.panics.push(format!(
            "STALL: no serial progress for {}s (hung after the last line)",
            stall.as_secs()
        ));
    }
    Ok(result)
}

/// A panic means the run is over: stop the VM instead of waiting for the
/// timeout. The analysis still reports the panic lines.
const PANIC_MARKERS: &[&str] = &[
    "KERNEL PANIC",
    "DOUBLE FAULT",
    "GPF:",
    "panic!",
    "BUGCHECK",
];

const CMD_PASS_MARKERS: &[&str] = &[
    "ALL_COMMAND_TESTS_PASSED",
    "TODAS_LAS_PRUEBAS_SUPERADAS",
    "TOTES_LES_PROVES_SUPERADES",
];
const CMD_FAIL_MARKERS: &[&str] = &[
    "SOME_TESTS_FAILED",
    "ALGUNAS_PRUEBAS_FALLARON",
    "ALGUNES_PROVES_HAN_FALLAT",
];
const CMD_DONE_MARKERS: &[&str] = &[
    "CMDTEST_COMPLETE",
    "PRUEBA_CMDTEST_COMPLETADA",
    "PROVA_CMDTEST_COMPLETADA",
];
const SH_PASS_MARKERS: &[&str] = &[
    "SHELL_TESTS_PASSED",
    "PRUEBAS_SHELL_SUPERADAS",
    "PROVES_SHELL_SUPERADES",
];
const SH_FAIL_MARKERS: &[&str] = &[
    "SHELL_TESTS_FAILED",
    "PRUEBAS_SHELL_FALLADAS",
    "PROVES_SHELL_FALLADES",
];
const SH_DONE_MARKERS: &[&str] = &[
    "SHTEST_COMPLETE",
    "PRUEBA_SHTEST_COMPLETADA",
    "PROVA_SHTEST_COMPLETADA",
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn userland_suites_finished(output_lines: &[String]) -> bool {
    let text = output_lines.join("\n");
    let cmd_done = contains_any(&text, CMD_DONE_MARKERS);
    let sh_done = contains_any(&text, SH_DONE_MARKERS);
    // The prompt is printed after every userland test binary has exited.
    let prompt = text.contains("C:\\>") || text.contains("Escriba AYUDA") || text.contains("Type HELP");
    (cmd_done && sh_done) || prompt
}

/// Append the serial bytes read since `offset` to `output_lines`, keeping a
/// partial last line in `pending`. Reading in 300 ms chunks used to split
/// markers (and the kernel summary) across two `output_lines` entries.
fn append_serial(pending: &mut String, output_lines: &mut Vec<String>, offset: &mut u64) {
    if let Ok((data, new_offset)) = read_serial_since(*offset) {
        *offset = new_offset;
        pending.push_str(&data);
        while let Some(pos) = pending.find('\n') {
            let raw: String = pending.drain(..=pos).collect();
            let clean = strip_ansi(raw.trim_end_matches(['\r', '\n']));
            if !clean.is_empty() {
                output_lines.push(clean.clone());
                print_serial_line(&clean, "");
            }
        }
    }
}

fn flush_pending(pending: &mut String, output_lines: &mut Vec<String>) {
    if !pending.is_empty() {
        let clean = strip_ansi(pending.trim_end_matches(['\r', '\n']));
        if !clean.is_empty() {
            output_lines.push(clean.clone());
            print_serial_line(&clean, "");
        }
        pending.clear();
    }
}

/// Read the serial log from `offset`. Returns the decoded chunk and the raw
/// byte length consumed: `str::len()` after `from_utf8_lossy` can differ from
/// the file bytes and would skip data on the next read.
fn read_serial_since(offset: u64) -> Result<(String, u64)> {
    let path = std::path::Path::new(SERIAL_LOG);
    if !path.exists() { return Ok((String::new(), offset)); }
    let data = std::fs::read(path)?;
    let len = data.len() as u64;
    if len <= offset { return Ok((String::new(), len)); }
    Ok((
        String::from_utf8_lossy(&data[offset as usize..]).to_string(),
        len,
    ))
}

fn print_serial_line(line: &str, _state: &str) {
    if line.contains("ALL_TESTS_COMPLETE") { println!("{} ALL TESTS COMPLETE", "[+]".bold().green()); }
    else if line.contains("Type HELP") || line.contains("Escriba AYUDA") || line.contains("C:\\>") { println!("{} Shell detected!", "[+]".bold().green()); }
    else if line.contains("NeoDOS Kernel v") || line.contains("Bootloader v") { println!("  {}", line); }
    else if line.contains("[✓]") || line.contains("[+]") { let clean = line.trim(); if clean.len() > 4 { println!("  {}", clean); } }
    else if line.contains("kernel tests") || line.contains("ALL TESTS COMPLETE") { println!("  [TEST] {}", line); }
    else if line.contains("[DHCPTEST]") { println!("  {}", line); }
    else if line.contains("PANIC") || line.contains("panic") { println!("  {} {}", "[!]".bold().red(), line); }
}

fn analyze_results(lines: &[String]) -> Result<TestResult> {
    let full_text = lines.join("\n");
    let mut kernel_count = None;
    let mut kernel_failed_count = None;
    let mut kernel_failed_tests = Vec::new();
    for line in lines {
        let clean = strip_ansi(line).trim().to_string();
        if let Some(rest) = clean.strip_prefix("All ") {
            if let Some(passed) = rest.strip_suffix(" kernel tests passed.") {
                kernel_count = passed.parse::<u32>().ok();
                kernel_failed_count = Some(0);
            }
        } else if let Some(rest) = clean.strip_suffix(" failed.") {
            if let Some((passed, failed)) = rest.split_once(" kernel tests passed, ") {
                kernel_count = passed.parse::<u32>().ok();
                kernel_failed_count = failed.parse::<u32>().ok();
            }
        }
        if let Some(test) = clean.strip_prefix("TEST ") {
            if let Some((name, _)) = test.split_once(" ... FAIL:") {
                kernel_failed_tests.push(name.to_string());
            }
        }
    }
    let kernel_ok = kernel_failed_count == Some(0)
        || (kernel_failed_count.is_none()
            && full_text.contains("ALL_TESTS_COMPLETE")
            && kernel_failed_tests.is_empty());
    // Command/Shell suites emit localized markers (es-ES/ca-ES by default);
    // relying on the English strings or on the shell prompt reported failures
    // as passed. The prompt fallback only applies when no marker was captured
    // at all (e.g. a minimal image without those binaries).
    let cmd_fail = contains_any(&full_text, CMD_FAIL_MARKERS);
    let cmd_pass = !cmd_fail && contains_any(&full_text, CMD_PASS_MARKERS);
    let sh_fail = contains_any(&full_text, SH_FAIL_MARKERS);
    let sh_pass = !sh_fail && contains_any(&full_text, SH_PASS_MARKERS);
    let has_shell = full_text.contains("C:\\>")
        || full_text.contains("Escriba AYUDA")
        || full_text.contains("Type HELP")
        || full_text.contains("Shell detected!");
    let cmd_ok = if cmd_fail { false } else if cmd_pass { true } else { kernel_ok && has_shell };
    let sh_ok = if sh_fail { false } else if sh_pass { true } else { kernel_ok && has_shell };
    let mut panics = vec![];
    for line in lines {
        let clean = strip_ansi(line);
        for kw in &["KERNEL PANIC", "DOUBLE FAULT", "GPF:", "panic!", "BUGCHECK"] {
            if clean.contains(kw) { panics.push(clean.clone()); }
        }
    }
    Ok(TestResult { kernel_tests_passed: kernel_ok, kernel_count, kernel_failed_count, kernel_failed_tests, command_tests_passed: cmd_ok, shell_tests_passed: sh_ok, panics })
}

fn print_test_result(result: &TestResult, elapsed: Duration) {
    println!("{}", "=".repeat(60));
    println!("{}", "TEST RESULTS".bold());
    println!("{}", "=".repeat(60));
    if result.kernel_tests_passed {
        if let Some(count) = result.kernel_count { println!("  {} Kernel tests: {} passed", "[PASS]".bold().green(), count); }
        else { println!("  {} Kernel tests passed", "[PASS]".bold().green()); }
    } else {
        if let (Some(passed), Some(failed)) = (result.kernel_count, result.kernel_failed_count) {
            println!("  {} Kernel tests: {} passed, {} failed", "[FAIL]".bold().red(), passed, failed);
        } else {
            println!("  {} Kernel tests FAILED", "[FAIL]".bold().red());
        }
        for test in &result.kernel_failed_tests { println!("    FAIL: {}", test); }
    }
    if result.command_tests_passed { println!("  {} Command tests passed", "[PASS]".bold().green()); }
    else { println!("  {} Command tests FAILED or not run", "[INFO]".bold().yellow()); }
    if result.shell_tests_passed { println!("  {} Shell tests passed", "[PASS]".bold().green()); }
    else { println!("  {} Shell tests FAILED or not run", "[INFO]".bold().yellow()); }
    if !result.panics.is_empty() {
        println!(); println!("  {} Panics detected:", "[!]".bold().red());
        for p in &result.panics { println!("    {}", p); }
    }
    println!();
    let overall_ok = result.kernel_tests_passed
        && result.command_tests_passed
        && result.shell_tests_passed
        && result.panics.is_empty();
    if overall_ok { println!("{} OVERALL: PASSED", "[✓]".bold().green()); }
    else { println!("{} OVERALL: FAILED", "[✗]".bold().red()); }
    println!("  Duration: {:.1}s", elapsed.as_secs_f64());
}

// DHCP Integration Test

pub fn run_dhcp_test(cfg: &Config, disc: &Discovery, backend: &str, timeout_secs: u64) -> Result<()> {
    let start = Instant::now();
    println!("{} NeoDOS DHCP Integration Test (bridge)", "[*]".bold().cyan());
    println!("  Backend: {}", backend);
    println!();

    let _ = std::fs::remove_file(SERIAL_LOG);
    if !cfg.neodos_root.join("disk_image.img").exists() {
        anyhow::bail!("disk_image.img not found. Run 'neodev build --image' first.");
    }

    println!("  Generating test registry hive...");
    let result = (|| -> Result<()> {
        image::generate_test_hive(cfg, true)?;
        let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");
        image::build_ne2_image(cfg, disc, &fs_image, "NEODOS", 25600, true)?;
        let esp_image = image::create_esp_image(cfg)?;
        image::create_gpt_image(cfg, &esp_image, &fs_image, &cfg.neodos_root.join("disk_image.img"))?;
        let _ = std::fs::remove_file(&esp_image);

        let vbox_backend = vmm::create_backend(backend)?;
        vbox_backend.check_prerequisites(cfg)?;

        let serial_path = std::path::PathBuf::from(SERIAL_LOG);
        let disk_image = cfg.neodos_root.join("disk_image.img");
        let vmcfg = VmConfig {
            name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
            efi: true, disk_image: disk_image.clone(), disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
            serial_file: Some(serial_path), network: NetworkMode::Bridged,
            resolution: cfg.vm_resolution,
            headless: true, gdb: false, gdb_port: 1234, storage_mode: StorageMode::Ahci,
            extra_disks: Vec::new(),
        };

        vbox_backend.ensure_vm(cfg, &vmcfg)?;
        println!("  Starting VM...");
        let backend_ref: &dyn vmm::HypervisorBackend = vbox_backend.as_ref();
        let mut instance = backend_ref.start_headless(cfg, &vmcfg)?;

        let result = wait_for_dhcp_result(&mut instance, timeout_secs, &start);
        let _ = instance.kill();
        result
    })();
    // Always restore the real hive, even if the image build or VM start failed.
    let _ = image::restore_hive(cfg);
    result
}

pub fn run_dhcp_test_qemu(cfg: &Config, disc: &Discovery, timeout_secs: u64) -> Result<()> {
    let start = Instant::now();
    println!("{} NeoDOS DHCP Integration Test (QEMU)", "[*]".bold().cyan());
    println!("  Network: user-mode (SLiRP)");
    println!();

    let _ = std::fs::remove_file(SERIAL_LOG);
    if !cfg.neodos_root.join("disk_image.img").exists() {
        anyhow::bail!("disk_image.img not found. Run 'neodev build --image' first.");
    }

    println!("  Generating test registry hive...");
    let result = (|| -> Result<()> {
        image::generate_test_hive(cfg, true)?;
        let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");
        image::build_ne2_image(cfg, disc, &fs_image, "NEODOS", 25600, true)?;
        let esp_image = image::create_esp_image(cfg)?;
        image::create_gpt_image(cfg, &esp_image, &fs_image, &cfg.neodos_root.join("disk_image.img"))?;
        let _ = std::fs::remove_file(&esp_image);

        let backend = vmm::create_backend("qemu")?;
        backend.check_prerequisites(cfg)?;

        let serial_path = std::path::PathBuf::from(SERIAL_LOG);
        let disk_image = cfg.neodos_root.join("disk_image.img");
        let vmcfg = VmConfig {
            name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
            efi: true, disk_image: disk_image.clone(), disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
            serial_file: Some(serial_path), network: NetworkMode::User,
            resolution: cfg.vm_resolution,
            headless: true, gdb: false, gdb_port: 1234, storage_mode: StorageMode::Ahci,
            extra_disks: Vec::new(),
        };

        println!("  Starting QEMU...");
        let backend_ref: &dyn vmm::HypervisorBackend = backend.as_ref();
        let mut instance = backend_ref.start_headless(cfg, &vmcfg)?;

        let result = wait_for_dhcp_result(&mut instance, timeout_secs, &start);
        let _ = instance.kill();
        result
    })();
    // Always restore the real hive, even if the image build or VM start failed.
    let _ = image::restore_hive(cfg);
    result
}

/// Localized `dhcptest` markers. The guest locale selects the strings, so the
/// parser accepts every shipped translation instead of only English.
const DHCP_COMPLETE_MARKERS: &[&str] = &[
    "DHCPTEST_COMPLETE",      // en-US
    "PRUEBA_DHCP_COMPLETADA", // es-ES
    "PROVA_DHCP_COMPLETADA",  // ca-ES
];
const DHCP_PASSED_MARKERS: &[&str] = &[
    "DHCPTEST_PASSED",      // en-US
    "PRUEBA_DHCP_SUPERADA", // es-ES
    "PROVA_DHCP_SUPERADA",  // ca-ES
];
const DHCP_FAILED_MARKERS: &[&str] = &[
    "DHCPTEST_FAILED",      // en-US
    "PRUEBA_DHCP_FALLADA",  // es-ES
    "PROVA_DHCP_FALLADA",   // ca-ES
];

fn contains_any_marker(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

fn dhcp_test_complete(text: &str) -> bool {
    contains_any_marker(text, DHCP_COMPLETE_MARKERS)
}

fn dhcp_test_passed(text: &str) -> bool {
    contains_any_marker(text, DHCP_PASSED_MARKERS)
}

fn wait_for_dhcp_result(instance: &mut Box<dyn vmm::VmInstance>, timeout_secs: u64, start: &Instant) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut output_lines: Vec<String> = vec![];
    let mut last_serial_len = 0u64;
    let mut dhcp_done = false;
    let mut dhcp_passed = false;

    println!("  Waiting for DHCP test to complete...");
    std::thread::sleep(Duration::from_secs(3));

    while Instant::now() < deadline {
        if let Some(exit_code) = instance.wait_timeout(Duration::from_millis(100))? {
            println!("  {} VM exited early (code {})", "[!]".bold().red(), exit_code); break;
        }
        if let Ok((new_data, new_offset)) = read_serial_since(last_serial_len) {
            last_serial_len = new_offset;
            for line in new_data.split('\n') {
                let clean = strip_ansi(line);
                if !clean.is_empty() { output_lines.push(clean.clone()); print_dhcp_serial_line(&clean); }
            }
        }
        let full_text = output_lines.join("\n");
        if dhcp_test_complete(&full_text) {
            dhcp_done = true;
            dhcp_passed = dhcp_test_passed(&full_text);
            println!("{} DHCP test {}", "[*]".bold().cyan(), if dhcp_passed { "PASSED" } else { "FAILED" });
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    let elapsed = start.elapsed();
    if !dhcp_done { println!("  {} DHCP test timed out after {:.0}s", "[!]".bold().red(), elapsed.as_secs_f64()); }
    println!();
    print_dhcp_test_result(&output_lines, dhcp_passed, dhcp_done, elapsed);

    Ok(())
}

fn print_dhcp_serial_line(line: &str) {
    if dhcp_test_complete(line) { println!("{} DHCP TEST COMPLETE", "[+]".bold().green()); }
    else if dhcp_test_passed(line) { println!("{} DHCP TEST PASSED", "[+]".bold().green()); }
    else if contains_any_marker(line, DHCP_FAILED_MARKERS) { println!("{} DHCP TEST FAILED", "[-]".bold().red()); }
    else if line.contains("[DHCPTEST]") {
        if line.contains("[PASS]") { println!("  {} {}", "[PASS]".bold().green(), line.trim()); }
        else if line.contains("[FAIL]") { println!("  {} {}", "[FAIL]".bold().red(), line.trim()); }
        else if line.contains("[WARN]") || line.contains("[INFO]") { println!("  {} {}", "[INFO]".bold().yellow(), line.trim()); }
        else { println!("  {}", line.trim()); }
    } else if line.contains("NeoDOS Kernel v") || line.contains("Bootloader v") { println!("  {}", line); }
    else if line.contains("[DHCPTEST] ERROR") || line.contains("PANIC") || line.contains("panic") { println!("  {} {}", "[!]".bold().red(), line); }
}

fn print_dhcp_test_result(lines: &[String], dhcp_passed: bool, dhcp_done: bool, elapsed: Duration) {
    println!("{}", "=".repeat(60));
    println!("{}", "DHCP TEST RESULTS".bold());
    println!("{}", "=".repeat(60));
    if dhcp_done {
        if dhcp_passed { println!("  {} DHCP test: PASSED", "[PASS]".bold().green()); }
        else { println!("  {} DHCP test: FAILED", "[FAIL]".bold().red()); }
    } else { println!("  {} DHCP test: TIMEOUT", "[!]".bold().red()); }
    println!("  Duration: {:.1}s", elapsed.as_secs_f64());
    println!();
    println!("{}", "SERIAL OUTPUT SUMMARY".bold());
    println!("{}", "-".repeat(60));
    for line in lines { if line.contains("[DHCPTEST]") { println!("  {}", line.trim()); } }
    println!();
    if dhcp_done && dhcp_passed { println!("{} DHCP INTEGRATION TEST: SUCCESS", "[✓]".bold().green()); }
    else { println!("{} DHCP INTEGRATION TEST: FAILED", "[✗]".bold().red()); }
    println!("  Duration: {:.1}s", elapsed.as_secs_f64());
}

fn strip_ansi(s: &str) -> String {
    let mut result = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next() == Some('[') { for ch in chars.by_ref() { if ch.is_ascii_alphabetic() { break; } } }
        } else { result.push(c); }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{analyze_results, dhcp_test_complete, dhcp_test_passed, flush_pending, is_stall,
                userland_suites_finished, TestResult};

    fn result_with(panics: &[&str]) -> TestResult {
        TestResult {
            kernel_tests_passed: true,
            kernel_count: Some(1148),
            kernel_failed_count: None,
            kernel_failed_tests: Vec::new(),
            command_tests_passed: false,
            shell_tests_passed: false,
            panics: panics.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn stall_is_retryable_but_assertion_failure_is_not() {
        assert!(is_stall(&result_with(&[
            "STALL: no serial progress for 120s (hung after the last line)"
        ])));
        assert!(!is_stall(&result_with(&["PANIC: kernel page fault"])));
        assert!(!is_stall(&result_with(&[])));
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn localized_command_failure_is_not_reported_as_pass() {
        let result = analyze_results(&lines(
            "All 1114 kernel tests passed.\n\
             ALL_TESTS_COMPLETE\n\
             CMDTEST_DEL: FAIL\n\
             ALGUNAS_PRUEBAS_FALLARON\n\
             PRUEBA_CMDTEST_COMPLETADA\n\
             PRUEBAS_SHELL_SUPERADAS\n\
             PRUEBA_SHTEST_COMPLETADA\n\
             C:\\>",
        )).unwrap();
        assert!(result.kernel_tests_passed);
        assert!(!result.command_tests_passed);
        assert!(result.shell_tests_passed);
    }

    #[test]
    fn localized_pass_markers_are_accepted_in_all_locales() {
        for (cmd, sh) in [
            ("ALL_COMMAND_TESTS_PASSED", "SHELL_TESTS_PASSED"),
            ("TODAS_LAS_PRUEBAS_SUPERADAS", "PRUEBAS_SHELL_SUPERADAS"),
            ("TOTES_LES_PROVES_SUPERADES", "PROVES_SHELL_SUPERADES"),
        ] {
            let text = format!("All 1114 kernel tests passed.\n{cmd}\n{sh}\n");
            let result = analyze_results(&lines(&text)).unwrap();
            assert!(result.command_tests_passed, "cmd marker: {cmd}");
            assert!(result.shell_tests_passed, "sh marker: {sh}");
        }
    }

    #[test]
    fn completed_kernel_suite_without_summary_line_passes() {
        // The summary line can be split across serial reads; the completion
        // marker plus no known failures is enough.
        let result = analyze_results(&lines("ALL_TESTS_COMPLETE")).unwrap();
        assert!(result.kernel_tests_passed);
    }

    #[test]
    fn userland_finish_requires_both_markers_or_prompt() {
        let both = lines("PRUEBA_CMDTEST_COMPLETADA\nPRUEBA_SHTEST_COMPLETADA");
        assert!(userland_suites_finished(&both));
        let only_cmd = lines("PRUEBA_CMDTEST_COMPLETADA");
        assert!(!userland_suites_finished(&only_cmd));
        let prompt = lines("C:\\>");
        assert!(userland_suites_finished(&prompt));
    }

    #[test]
    fn pending_partial_line_is_flushed_whole() {
        let mut pending = String::from("PRUEBA_CMDTEST_COMPLETADA");
        let mut out = Vec::new();
        flush_pending(&mut pending, &mut out);
        assert_eq!(out, vec!["PRUEBA_CMDTEST_COMPLETADA"]);
        assert!(pending.is_empty());
    }

    #[test]
    fn dhcp_markers_match_every_shipped_locale() {
        for marker in ["DHCPTEST_COMPLETE", "PRUEBA_DHCP_COMPLETADA", "PROVA_DHCP_COMPLETADA"] {
            assert!(dhcp_test_complete(marker), "completion marker not parsed: {}", marker);
        }
        for marker in ["DHCPTEST_PASSED", "PRUEBA_DHCP_SUPERADA", "PROVA_DHCP_SUPERADA"] {
            assert!(dhcp_test_passed(marker), "pass marker not parsed: {}", marker);
        }
    }

    #[test]
    fn dhcp_markers_ignore_unrelated_serial_lines() {
        let line = "[DHCPTEST] OFFER from 10.0.1.1: IP=10.0.1.22";
        assert!(!dhcp_test_complete(line));
        assert!(!dhcp_test_passed(line));
    }

    #[test]
    fn parses_all_passed_summary() {
        let result = analyze_results(&["All 685 kernel tests passed.".into()]).unwrap();
        assert!(result.kernel_tests_passed);
        assert_eq!(result.kernel_count, Some(685));
        assert_eq!(result.kernel_failed_count, Some(0));
    }

    #[test]
    fn parses_real_failures_and_names() {
        let result = analyze_results(&[
            "TEST rq_one ... FAIL: assertion failed".into(),
            "2 kernel tests passed, 1 failed.".into(),
        ]).unwrap();
        assert!(!result.kernel_tests_passed);
        assert_eq!(result.kernel_failed_count, Some(1));
        assert_eq!(result.kernel_failed_tests, vec!["rq_one"]);
    }

    #[test]
    fn ignores_fail_text_without_kernel_summary() {
        let result = analyze_results(&["expected message: FAIL is not a test result".into()]).unwrap();
        assert!(!result.kernel_tests_passed);
        assert!(result.kernel_failed_tests.is_empty());
    }
}
