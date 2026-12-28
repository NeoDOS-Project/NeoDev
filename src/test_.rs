use crate::config::Config;
use crate::discovery::Discovery;
use crate::image;
use crate::vmm;
use crate::vmm::{NetworkMode, StorageMode, VmConfig};
use anyhow::{Context, Result};
use colored::*;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static SERIAL_ATTEMPT: AtomicU32 = AtomicU32::new(0);

fn new_serial_log(cfg: &Config, tag: &str) -> Result<PathBuf> {
    let dir = cfg.neodos_root.join("target").join("neodev-test-logs");
    std::fs::create_dir_all(&dir)?;
    let n = SERIAL_ATTEMPT.fetch_add(1, Ordering::Relaxed) + 1;
    Ok(dir.join(format!("{}-{:04}-{}.log", tag, n, std::process::id())))
}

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
    /// Strict campaign mode: a retry (even if it later passes) is a failure.
    pub strict: bool,
}

#[derive(Debug, Clone)]
pub struct TestResult {
    pub kernel_tests_passed: bool,
    pub kernel_count: Option<u32>,
    pub kernel_failed_count: Option<u32>,
    pub kernel_failed_tests: Vec<String>,
    pub command_tests_passed: bool,
    pub shell_tests_passed: bool,
    /// Actual guest panic lines only. Stall/timeout/strict findings live in
    /// their dedicated structured fields below.
    pub panics: Vec<String>,
    pub probe_failures: Vec<String>,
    pub missing_probes: Vec<String>,
    pub skipped_probes: Vec<String>,
    /// Any VM exit observed before the harness stopped it is unexpected:
    /// there is no controlled guest shutdown protocol for `neodev test`.
    pub unexpected_exit: Option<String>,
    pub timed_out: bool,
    pub stalled: bool,
    pub cleanup_failure: Option<String>,
    pub strict_violation: Option<String>,
    pub retried: bool,
    /// All-vCPU diagnostic state captured before the VM was stopped on failure.
    pub vm_state: Option<String>,
    pub log_path: String,
}

impl TestResult {
    /// Single source of truth for an attempt/iteration verdict. Every failure
    /// category must be clean; any cleanup or strict-mode violation fails.
    pub fn is_success(&self) -> bool {
        self.kernel_tests_passed
            && self.command_tests_passed
            && self.shell_tests_passed
            && self.panics.is_empty()
            && self.probe_failures.is_empty()
            && self.missing_probes.is_empty()
            && self.unexpected_exit.is_none()
            && !self.timed_out
            && !self.stalled
            && self.cleanup_failure.is_none()
            && self.strict_violation.is_none()
    }

    /// Structured failure categories, kept separate from panic text so callers
    /// can distinguish emulator stalls/timeouts from guest assertions.
    pub fn failure_categories(&self) -> Vec<&'static str> {
        let mut categories = Vec::new();
        if self.unexpected_exit.is_some() {
            categories.push("unexpected_exit");
        }
        if self.timed_out {
            categories.push("timed_out");
        }
        if self.stalled {
            categories.push("stalled");
        }
        if self.cleanup_failure.is_some() {
            categories.push("cleanup_failure");
        }
        if self.strict_violation.is_some() {
            categories.push("strict_violation");
        }
        if !self.panics.is_empty() {
            categories.push("panics");
        }
        if !self.kernel_tests_passed {
            if !self.kernel_failed_tests.is_empty()
                || self.kernel_failed_count.unwrap_or(0) > 0
            {
                categories.push("kernel_assertion");
            } else if self.unexpected_exit.is_none()
                && !self.timed_out
                && !self.stalled
                && self.cleanup_failure.is_none()
            {
                categories.push("kernel_incomplete");
            }
        }
        if (!self.command_tests_passed || !self.shell_tests_passed)
            && self.unexpected_exit.is_none()
            && !self.timed_out
            && !self.stalled
        {
            categories.push("suite_failure");
        }
        if (!self.probe_failures.is_empty() || !self.missing_probes.is_empty())
            && self.unexpected_exit.is_none()
            && !self.timed_out
            && !self.stalled
        {
            categories.push("probe_failure");
        }
        categories
    }
}

/// One concrete VM attempt, kept even when a later retry succeeds so failed
/// diagnostics and serial logs are never discarded.
#[derive(Debug, Clone)]
pub struct AttemptResult {
    pub iteration: u32,
    /// 1-based attempt number within its iteration.
    pub attempt: u32,
    pub result: TestResult,
    pub elapsed: Duration,
}

/// Aggregated verdict for the whole `neodev test` invocation.
#[derive(Debug, Clone)]
pub struct CampaignResult {
    /// Every attempt in chronological order, including failed retries.
    pub attempts: Vec<AttemptResult>,
    /// Final attempt result for each iteration, with strict violations applied.
    pub iterations: Vec<TestResult>,
    pub strict: bool,
    pub elapsed: Duration,
}

impl CampaignResult {
    /// Authoritative campaign verdict; `cmd_test` and the final output consult
    /// only this. Any failed iteration, cleanup failure or strict violation
    /// fails the whole campaign.
    pub fn is_success(&self) -> bool {
        !self.iterations.is_empty()
            && self.iterations.iter().all(TestResult::is_success)
            && self
                .attempts
                .iter()
                .all(|a| a.result.cleanup_failure.is_none())
    }

    pub fn total_retries(&self) -> usize {
        self.attempts.iter().filter(|a| a.attempt > 1).count()
    }
}

pub fn run_tests(cfg: &Config, disc: &Discovery, opts: &TestOptions) -> Result<CampaignResult> {
    if opts.iterations == 0 {
        anyhow::bail!("iterations must be >= 1");
    }
    println!("{} NeoDOS Test Runner", "[*]".bold().cyan());
    println!("  Backend: {}", opts.backend);
    if opts.strict {
        println!("  Mode: strict (any retry/unexpected exit/timeout fails)");
    }
    println!();

    let mut stdout = std::io::stdout();
    run_campaign_with_writer(opts, |iter, attempt| {
        if opts.fresh_disk {
            refresh_disk_image(cfg, disc)?;
        }
        run_single_test(cfg, opts, iter, attempt)
    }, &mut stdout)
}

fn write_line(out: &mut dyn std::io::Write, line: &str) {
    let _ = writeln!(out, "{line}");
}

/// Run all iterations/retries, retaining every attempt and printing only
/// per-attempt detail plus one authoritative final `OVERALL:` line.
fn run_campaign_with_writer<F>(
    opts: &TestOptions,
    mut run_attempt: F,
    out: &mut dyn std::io::Write,
) -> Result<CampaignResult>
where
    F: FnMut(u32, u32) -> Result<AttemptResult>,
{
    if opts.iterations == 0 {
        anyhow::bail!("iterations must be >= 1");
    }
    let campaign_start = Instant::now();
    let mut attempts: Vec<AttemptResult> = Vec::new();
    let mut iterations: Vec<TestResult> = Vec::new();

    for iter in 1..=opts.iterations {
        if opts.iterations > 1 {
            write_line(
                out,
                &format!(
                    "{} Iteration {}/{}",
                    "[*]".bold().cyan(),
                    iter,
                    opts.iterations
                ),
            );
        }
        let mut attempt_no = 0u32;
        loop {
            attempt_no += 1;
            let attempt = run_attempt(iter, attempt_no)?;
            write_line(out, &render_attempt_result(&attempt));
            attempts.push(attempt.clone());

            let retries_used = attempt_no - 1;
            if is_stall(&attempt.result) && retries_used < opts.stall_retries {
                write_line(
                    out,
                    &format!(
                        "{} Iteration {} attempt {} stalled; retry {}/{} (log {})",
                        "[!]".bold().yellow(),
                        iter,
                        attempt_no,
                        retries_used + 1,
                        opts.stall_retries,
                        attempt.result.log_path
                    ),
                );
                continue;
            }

            let mut final_result = attempt.result.clone();
            if attempt_no > 1 {
                final_result.retried = true;
                if opts.strict {
                    final_result.strict_violation = Some(format!(
                        "strict mode: iteration required {} retr{} after stall",
                        retries_used,
                        if retries_used == 1 { "y" } else { "ies" }
                    ));
                }
            }
            iterations.push(final_result);
            break;
        }
    }

    let elapsed = campaign_start.elapsed();
    let campaign = CampaignResult {
        attempts,
        iterations,
        strict: opts.strict,
        elapsed,
    };
    write_line(out, &render_campaign_result(&campaign));
    Ok(campaign)
}

/// A stall (no serial progress) is an emulator-timing artefact, not a test
/// assertion: retrying a fresh boot is safe only when nothing else failed.
fn is_stall(result: &TestResult) -> bool {
    result.stalled
        && result.unexpected_exit.is_none()
        && !result.timed_out
        && result.cleanup_failure.is_none()
        && result.strict_violation.is_none()
        && result.panics.is_empty()
        && result.kernel_failed_tests.is_empty()
        && result.kernel_failed_count.unwrap_or(0) == 0
        && result.probe_failures.is_empty()
}

/// Rebuild the boot disk from the current build artifacts, with the test hive
/// enabled, so each run starts from the same pristine filesystem.
fn refresh_disk_image(cfg: &Config, disc: &Discovery) -> Result<()> {
    println!("{} Refreshing disk image from build artifacts...", "[*]".bold().cyan());
    let result = (|| -> Result<()> {
        image::generate_test_hive(cfg, false)?;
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
    // Always restore the pristine hive, including when generation/build fails.
    let restore = image::restore_hive(cfg);
    merge_with_restore(result, restore)
}

fn run_single_test(cfg: &Config, opts: &TestOptions, iteration: u32, attempt: u32) -> Result<AttemptResult> {
    let start = Instant::now();

    let disk_image = cfg.neodos_root.join("disk_image.img");
    if !disk_image.exists() {
        anyhow::bail!("disk_image.img not found. Run 'neodev build --image' first.");
    }

    let backend = vmm::create_backend(&opts.backend)?;
    backend.check_prerequisites(cfg)?;

    let serial_path = new_serial_log(cfg, "iter")?;
    let _ = std::fs::remove_file(&serial_path);
    let vmcfg = VmConfig {
        name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
        efi: true, disk_image: disk_image.clone(), disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
        serial_file: Some(serial_path.clone()), network: vmm::NetworkMode::User,
        resolution: cfg.vm_resolution,
        headless: true, gdb: false, gdb_port: 1234, storage_mode: opts.storage,
        extra_disks: Vec::new(),
    };

    let backend_ref: &dyn vmm::HypervisorBackend = backend.as_ref();
    let mut instance = backend_ref.start_headless(cfg, &vmcfg)
        .map_err(|e| anyhow::anyhow!(
            "Failed to start headless VM (backend: {}): {}\n\
             Ensure the VM is properly created with 'neodev vm create --backend {}'",
            opts.backend, e, opts.backend
        ))?;

    std::thread::sleep(Duration::from_secs(3));
    let wait_result = wait_for_test_completion(instance.as_mut(), opts.timeout, &serial_path);
    let failure_capture = match &wait_result {
        Ok(result) if result.is_success() => None,
        _ => Some(match instance.capture_diagnostics() {
            Ok(state) if !state.trim().is_empty() => state,
            Ok(_) => "diagnostic monitor returned no state".to_string(),
            Err(e) => format!("failed to capture VM diagnostics: {e:#}"),
        }),
    };
    let finished = finish_attempt_after_wait(instance.as_mut(), wait_result, &serial_path);
    let mut result = match finished {
        Ok(result) => result,
        Err(err) => {
            return Err(match failure_capture {
                Some(state) => err.context(format!("VM state captured before failure:\n{state}")),
                None => err,
            });
        }
    };
    result.vm_state = failure_capture;
    Ok(AttemptResult {
        iteration,
        attempt,
        result,
        elapsed: start.elapsed(),
    })
}

/// Always stop the VM after a started run, including when waiting failed. A
/// kill failure is recorded as a cleanup failure and can never be success.
fn finish_attempt_after_wait(
    instance: &mut dyn vmm::VmInstance,
    wait_result: Result<TestResult>,
    serial_path: &Path,
) -> Result<TestResult> {
    // Check one last time before issuing stop: an already-exited VM must not
    // turn into a passing result, and cleanup errors must remain visible.
    let pre_stop_exit = instance.wait_timeout(Duration::ZERO);
    let kill_result = instance.kill();
    let log_path = serial_path.display().to_string();
    match (wait_result, kill_result) {
        (Ok(mut result), Ok(())) => {
            result.log_path = log_path;
            match pre_stop_exit {
                Ok(Some(exit)) => {
                    if result.unexpected_exit.is_none() {
                        result.unexpected_exit = Some(format!(
                            "VM exited unexpectedly before host stop ({exit})"
                        ));
                    }
                }
                Ok(None) => {}
                Err(wait_err) => {
                    result.cleanup_failure = Some(format!(
                        "failed to verify VM state before stop: {wait_err:#}"
                    ));
                }
            }
            Ok(result)
        }
        (Ok(mut result), Err(kill_err)) => {
            result.log_path = log_path;
            result.cleanup_failure = Some(format!(
                "failed to stop VM after test: {kill_err:#}"
            ));
            Ok(result)
        }
        (Err(wait_err), Ok(())) => match pre_stop_exit {
            Ok(_) => Err(wait_err),
            Err(pre_err) => Err(wait_err.context(format!(
                "also failed to check VM state before stop: {pre_err:#}"
            ))),
        },
        (Err(wait_err), Err(kill_err)) => Err(wait_err.context(format!(
            "also failed to stop VM after test error: {kill_err:#}"
        ))),
    }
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

fn wait_for_test_completion(
    instance: &mut dyn vmm::VmInstance,
    timeout_secs: u64,
    serial_path: &Path,
) -> Result<TestResult> {
    let stall = stall_timeout();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut last_progress = Instant::now();
    let mut last_meaningful = 0usize;
    let mut stalled = false;
    let mut timed_out = false;
    let mut unexpected_exit: Option<String> = None;
    let mut output_lines: Vec<String> = vec![];
    let mut pending = String::new();
    let mut last_serial_len = 0u64;
    let mut saw_all_complete = false;
    let mut finished = false;

    'outer: while Instant::now() < deadline {
        if let Some(exit) = instance.wait_timeout(Duration::from_millis(100))? {
            flush_pending(&mut pending, &mut output_lines);
            unexpected_exit = Some(format!("VM exited unexpectedly before test completion ({})", exit));
            break;
        }
        append_serial(&mut pending, &mut output_lines, &mut last_serial_len, serial_path)?;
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
        if !saw_all_complete && output_lines.iter().any(|l| strip_ansi(l).trim() == "ALL_TESTS_COMPLETE") {
            saw_all_complete = true;
        }
        if saw_all_complete {
            // Wait for both localized userland suites (PASS/DONE markers).
            // The shell prompt alone is never completion evidence.
            loop {
                if userland_suites_finished(&output_lines) {
                    // The guest test image must stay alive in the shell until
                    // the host stops it. Re-check liveness at completion so a
                    // crash/panic immediately after the final markers cannot
                    // be reported as PASS.
                    match instance.wait_timeout(Duration::ZERO) {
                        Ok(Some(exit)) => {
                            unexpected_exit = Some(format!(
                                "VM exited unexpectedly at test completion ({exit})"
                            ));
                            finished = false;
                        }
                        Ok(None) => finished = true,
                        Err(e) => return Err(e).context("failed to check VM liveness at completion"),
                    }
                    break 'outer;
                }
                if Instant::now() >= deadline {
                    timed_out = true;
                    break 'outer;
                }
                if let Some(exit) = instance.wait_timeout(Duration::from_millis(100))? {
                    flush_pending(&mut pending, &mut output_lines);
                    unexpected_exit = Some(format!(
                        "VM exited unexpectedly while waiting for userland tests ({})", exit
                    ));
                    break 'outer;
                }
                std::thread::sleep(Duration::from_millis(300));
                append_serial(&mut pending, &mut output_lines, &mut last_serial_len, serial_path)?;
                let meaningful = meaningful_lines(&output_lines);
                if meaningful > last_meaningful {
                    last_meaningful = meaningful;
                    last_progress = Instant::now();
                } else if last_progress.elapsed() > stall {
                    stalled = true;
                    break 'outer;
                }
                if contains_any(&output_lines.join("\n"), PANIC_MARKERS) {
                    break 'outer;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if Instant::now() >= deadline && !finished && unexpected_exit.is_none() && !stalled {
        timed_out = true;
    }
    flush_pending(&mut pending, &mut output_lines);
    let mut result = analyze_results(&output_lines)?;
    result.unexpected_exit = unexpected_exit;
    result.stalled = stalled;
    result.timed_out = timed_out && !finished;
    // Stall/timeout are structured flags, never synthetic panic entries.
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

struct RequiredProbe {
    name: &'static str,
    pass_markers: &'static [&'static str],
}

/// Required guest probes launched by NeoInit with the test hive enabled.
/// Every marker must be present; absence is a failure, never an implicit pass.
const REQUIRED_PROBES: &[RequiredProbe] = &[
    RequiredProbe { name: "NEMAUTH", pass_markers: &[
        "[NEMAUTH] PASS non-admin denied with EPERM",
        "[NEMAUTH] PASS admin authorized (loader reached)",
    ] },
    RequiredProbe { name: "NEMLOAD", pass_markers: &[
        "[NEMLOAD] PASS both malformed images rejected",
    ] },
    RequiredProbe { name: "PACK", pass_markers: &[
        "[PACK] PASS manifest/signature/install/corrupt/traversal",
    ] },
    RequiredProbe { name: "AIO", pass_markers: &[
        "[AIO] PASS async write/read/completion",
    ] },
    RequiredProbe { name: "STORAGE", pass_markers: &[
        "[STORAGE] PASS disks/partitions/volumes/mounts",
    ] },
    RequiredProbe { name: "NEODISK selftest", pass_markers: &[
        "[NEODISK] SELFTEST PASS",
    ] },
    RequiredProbe { name: "NEODISK contract", pass_markers: &[
        "[NEODISK] CONTRACT PASS",
    ] },
    RequiredProbe { name: "WAITTEST", pass_markers: &[
        "[WAITTEST] PASS",
    ] },
    RequiredProbe { name: "TCPTEST", pass_markers: &["[tcptest] PASS"] },
    RequiredProbe { name: "NETCLI", pass_markers: &["[netcli] PASS"] },
    RequiredProbe { name: "NETSRV", pass_markers: &["[netsrv] PASS"] },
];

const PROBE_FAIL_MARKERS: &[&str] = &[
    "[PACK] FAIL",
    "[AIO] FAIL",
    "[STORAGE] FAIL",
    "[WAITTEST] FAIL",
    "[NEMAUTH] FAIL",
    "[NEMLOAD] FAIL",
    "[NEODISK] SELFTEST FAIL",
    "[NEODISK] CONTRACT FAIL",
    "[NEODISK] FORMATTEST FAIL",
    "[NEODISK] SHELLTEST FAIL",
    "[DUABILITY] FAIL",
    "[DURABILITY] FAIL",
    "[tcptest] FAIL",
    "[netcli] FAIL",
    "[netsrv] FAIL",
    "DHCPTEST_FAILED",
    "PRUEBA_DHCP_FALLADA",
    "PROVA_DHCP_FALLADA",
    "[neoinit] test not found or failed:",
    "[neoinit] shell wait FAILED",
    "[neoinit] spawn FAILED",
    "[neoinit] splash fallback dismiss FAILED",
    "shell stop unconfirmed",
    "shell stop still unconfirmed",
    "; stop unconfirmed",
    "stop still unconfirmed",
    "[TRUSTAUTH] FAIL",
    "[TRUSTPERSIST] import FAILED",
    "[ACL] FAIL",
    "[I18N] FAIL",
    "[FILE] FAIL",
    "[SEEK] FAIL",
    "[SUBST] FAIL",
    "[USERWIN] FAIL",
    "[PRIVSET] FAIL",
    "[PATHSLASH] FAIL",
    "[SMPKILL] FAIL",
    "[USERLOCALE] FAIL",
    "[LOCALEAUTH] FAIL",
    "[TRUSTREPAIR] FAIL",
    "[HTTPS] FAIL",
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn structured_marker_body(line: &str) -> &str {
    let mut s = line.trim();
    // Guest suites sometimes prefix the marker with a structured [TAG] token
    // (for example "[CMDTEST] TODAS_LAS_PRUEBAS_SUPERADAS"). Strip only
    // complete leading bracket tags; arbitrary text/prefixes never match.
    while s.starts_with('[') {
        if let Some(end) = s.find(']') {
            s = s[end + 1..].trim_start();
        } else {
            break;
        }
    }
    s
}

fn line_is_marker(line: &str, markers: &[&str]) -> bool {
    let clean = strip_ansi(line);
    let trimmed = clean.trim();
    let body = structured_marker_body(trimmed);
    markers.iter().any(|m| trimmed == *m || body == *m)
}

fn lines_have_marker(output_lines: &[String], markers: &[&str]) -> bool {
    output_lines.iter().any(|l| line_is_marker(l, markers))
}

fn userland_suites_finished(output_lines: &[String]) -> bool {
    // Prompt text is never evidence that suites ran; require both localized
    // completion markers on their own lines.
    lines_have_marker(output_lines, CMD_DONE_MARKERS)
        && lines_have_marker(output_lines, SH_DONE_MARKERS)
}

/// Append the serial bytes read since `offset` to `output_lines`, keeping a
/// partial last line in `pending`. Reading in 300 ms chunks used to split
/// markers (and the kernel summary) across two `output_lines` entries.
fn append_serial(
    pending: &mut String,
    output_lines: &mut Vec<String>,
    offset: &mut u64,
    path: &Path,
) -> Result<()> {
    let (data, new_offset) = read_serial_since(path, *offset)?;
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
    Ok(())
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
fn read_serial_since(path: &Path, offset: u64) -> Result<(String, u64)> {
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
    let clean_lines: Vec<String> = lines
        .iter()
        .map(|l| strip_ansi(l).trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let has_exact = |markers: &[&str]| -> bool {
        lines_have_marker(&clean_lines, markers)
    };

    let mut kernel_count = None;
    let mut kernel_failed_count = None;
    let mut kernel_failed_tests = Vec::new();
    for clean in &clean_lines {
        if let Some(rest) = clean.strip_prefix("All ") {
            if let Some(passed) = rest.strip_suffix(" kernel tests passed.") {
                if let Ok(n) = passed.parse::<u32>() {
                    kernel_count = Some(n);
                    kernel_failed_count = Some(0);
                }
            }
        } else if let Some(body) = clean.strip_suffix(" failed.") {
            if let Some((passed, failed)) = body.split_once(" kernel tests passed, ") {
                if let (Ok(p), Ok(f)) = (passed.parse::<u32>(), failed.parse::<u32>()) {
                    kernel_count = Some(p);
                    kernel_failed_count = Some(f);
                }
            }
        }
        if let Some(test) = clean.strip_prefix("TEST ") {
            if let Some((name, _)) = test.split_once(" ... FAIL:") {
                kernel_failed_tests.push(name.to_string());
            }
        }
    }
    let kernel_complete = clean_lines.iter().any(|l| l == "ALL_TESTS_COMPLETE");
    // Explicit summary AND completion marker are both mandatory; a parsed
    // count of 0 or a malformed summary is never success.
    let kernel_ok = kernel_count.is_some_and(|n| n > 0)
        && kernel_failed_count == Some(0)
        && kernel_failed_tests.is_empty()
        && kernel_complete;

    // Command/Shell suites: exact localized PASS and DONE marker lines, no
    // exact localized failure marker. Prompt text never counts.
    let cmd_fail = has_exact(CMD_FAIL_MARKERS);
    let cmd_pass = has_exact(CMD_PASS_MARKERS);
    let cmd_done = has_exact(CMD_DONE_MARKERS);
    let sh_fail = has_exact(SH_FAIL_MARKERS);
    let sh_pass = has_exact(SH_PASS_MARKERS);
    let sh_done = has_exact(SH_DONE_MARKERS);
    let cmd_ok = cmd_pass && cmd_done && !cmd_fail;
    let sh_ok = sh_pass && sh_done && !sh_fail;

    let mut panics = vec![];
    let mut probe_failures = vec![];
    let mut skipped_probes = vec![];
    for clean in &clean_lines {
        for kw in &["KERNEL PANIC", "DOUBLE FAULT", "GPF:", "panic!", "BUGCHECK"] {
            if clean.contains(kw) {
                panics.push(clean.clone());
                break;
            }
        }
        let mut failed = false;
        if let Some(rest) = clean.strip_prefix('[') {
            if let Some((_tag, body)) = rest.split_once(']') {
                let body = body.trim_start();
                let looks_failed = body.starts_with("FAIL")
                    || body.contains(" FAIL")
                    || body.contains("FAILED")
                    || body.starts_with("test not found or failed:")
                    || body.starts_with("shell wait FAILED")
                    || body.starts_with("shell close FAILED")
                    || body.starts_with("shell terminate FAILED")
                    || body.starts_with("shell reap wait FAILED")
                    || body.starts_with("spawn FAILED")
                    || body.starts_with("splash fallback dismiss FAILED")
                    || body.contains("stop unconfirmed")
                    || body.contains("stop still unconfirmed");
                if looks_failed
                    && !body.starts_with("SKIP")
                    && !body.to_ascii_lowercase().contains("skipped")
                    && !body.starts_with("PASS")
                {
                    failed = true;
                }
            }
        }
        if !failed {
            for kw in PROBE_FAIL_MARKERS {
                if clean.starts_with(kw) {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            probe_failures.push(clean.clone());
        }
        if clean.contains(" SKIP") || clean.contains(" skipped") {
            skipped_probes.push(clean.clone());
        }
    }
    let mut missing_probes = vec![];
    for probe in REQUIRED_PROBES {
        let missing = probe.pass_markers.iter().any(|m| !clean_lines.iter().any(|l| l == m));
        if missing {
            missing_probes.push(probe.name.to_string());
        }
    }
    // De-duplicate failure lines while keeping first occurrence order.
    let mut unique_failures = Vec::new();
    for p in probe_failures {
        if !unique_failures.contains(&p) { unique_failures.push(p); }
    }
    Ok(TestResult {
        kernel_tests_passed: kernel_ok,
        kernel_count,
        kernel_failed_count,
        kernel_failed_tests,
        command_tests_passed: cmd_ok,
        shell_tests_passed: sh_ok,
        panics,
        probe_failures: unique_failures,
        missing_probes,
        skipped_probes,
        unexpected_exit: None,
        timed_out: false,
        stalled: false,
        cleanup_failure: None,
        strict_violation: None,
        retried: false,
        vm_state: None,
        log_path: String::new(),
    })
}

fn render_attempt_result(attempt: &AttemptResult) -> String {
    let result = &attempt.result;
    let mut out = String::new();
    let _ = writeln!(&mut out, "{}", "-".repeat(72));
    let _ = writeln!(
        &mut out,
        "Attempt result: iteration {}, attempt {}",
        attempt.iteration, attempt.attempt
    );
    if result.kernel_tests_passed {
        if let Some(count) = result.kernel_count {
            let _ = writeln!(&mut out, "  {} Kernel tests: {} passed", "[PASS]".bold().green(), count);
        } else {
            let _ = writeln!(&mut out, "  {} Kernel tests passed", "[PASS]".bold().green());
        }
    } else {
        if let (Some(passed), Some(failed)) = (result.kernel_count, result.kernel_failed_count) {
            let _ = writeln!(
                &mut out,
                "  {} Kernel tests: {} passed, {} failed",
                "[FAIL]".bold().red(),
                passed,
                failed
            );
        } else {
            let _ = writeln!(&mut out, "  {} Kernel tests FAILED", "[FAIL]".bold().red());
        }
        for test in &result.kernel_failed_tests {
            let _ = writeln!(&mut out, "    FAIL: {}", test);
        }
    }
    if result.command_tests_passed {
        let _ = writeln!(&mut out, "  {} Command tests passed", "[PASS]".bold().green());
    } else {
        let _ = writeln!(&mut out, "  {} Command tests FAILED or not run", "[INFO]".bold().yellow());
    }
    if result.shell_tests_passed {
        let _ = writeln!(&mut out, "  {} Shell tests passed", "[PASS]".bold().green());
    } else {
        let _ = writeln!(&mut out, "  {} Shell tests FAILED or not run", "[INFO]".bold().yellow());
    }
    if let Some(ref exit) = result.unexpected_exit {
        let _ = writeln!(&mut out, "  {} Unexpected VM exit: {}", "[!]".bold().red(), exit);
    }
    if result.timed_out {
        let _ = writeln!(&mut out, "  {} Test run TIMED OUT", "[!]".bold().red());
    }
    if result.stalled {
        let _ = writeln!(
            &mut out,
            "  {} Test run STALLED (retryable only when it is the sole failure)",
            "[!]".bold().yellow()
        );
    }
    if let Some(ref cleanup) = result.cleanup_failure {
        let _ = writeln!(&mut out, "  {} Cleanup failure: {}", "[!]".bold().red(), cleanup);
    }
    if let Some(ref violation) = result.strict_violation {
        let _ = writeln!(&mut out, "  {} Strict violation: {}", "[!]".bold().red(), violation);
    }
    if result.retried && result.is_success() && result.strict_violation.is_none() {
        let _ = writeln!(
            &mut out,
            "  {} Passed after retry (non-strict mode)",
            "[!]".bold().yellow()
        );
    }
    if !result.log_path.is_empty() {
        let _ = writeln!(&mut out, "  Serial log: {}", result.log_path);
    }
    if let Some(ref state) = result.vm_state {
        let _ = writeln!(&mut out, "  {} VM state (all vCPUs) captured at failure:", "[!]".bold().yellow());
        for line in state.lines() {
            let _ = writeln!(&mut out, "    {}", line);
        }
    }
    if !result.panics.is_empty() {
        let _ = writeln!(&mut out, "  {} Panics detected:", "[!]".bold().red());
        for p in &result.panics {
            let _ = writeln!(&mut out, "    {}", p);
        }
    }
    if !result.probe_failures.is_empty() {
        let _ = writeln!(&mut out, "  {} Guest probe failures:", "[!]".bold().red());
        for p in &result.probe_failures {
            let _ = writeln!(&mut out, "    {}", p);
        }
    }
    if !result.missing_probes.is_empty() {
        let _ = writeln!(&mut out, "  {} Missing required probes:", "[!]".bold().red());
        for p in &result.missing_probes {
            let _ = writeln!(&mut out, "    {}", p);
        }
    }
    if !result.skipped_probes.is_empty() {
        let _ = writeln!(&mut out, "  {} Skipped optional probes:", "[*]".bold().yellow());
        for p in &result.skipped_probes {
            let _ = writeln!(&mut out, "    {}", p);
        }
    }
    let status = if result.is_success() { "PASSED" } else { "FAILED" };
    let _ = writeln!(
        &mut out,
        "  Attempt status: {}  Duration: {:.1}s",
        status,
        attempt.elapsed.as_secs_f64()
    );
    out
}

fn render_campaign_result(campaign: &CampaignResult) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "{}", "=".repeat(72));
    let _ = writeln!(&mut out, "{}", "CAMPAIGN RESULT".bold());
    let _ = writeln!(&mut out, "{}", "=".repeat(72));
    let _ = writeln!(
        &mut out,
        "  Iterations: {}  Attempts: {}  Retries: {}{}",
        campaign.iterations.len(),
        campaign.attempts.len(),
        campaign.total_retries(),
        if campaign.strict { "  Mode: strict" } else { "" }
    );
    for (idx, result) in campaign.iterations.iter().enumerate() {
        let status = if result.is_success() { "PASSED" } else { "FAILED" };
        let _ = writeln!(&mut out, "  Iteration {}: {}", idx + 1, status);
        if let Some(ref exit) = result.unexpected_exit {
            let _ = writeln!(&mut out, "    Unexpected VM exit: {}", exit);
        }
        if result.timed_out {
            let _ = writeln!(&mut out, "    Timed out: true");
        }
        if result.stalled {
            let _ = writeln!(&mut out, "    Stalled: true");
        }
        if let Some(ref cleanup) = result.cleanup_failure {
            let _ = writeln!(&mut out, "    Cleanup failure: {}", cleanup);
        }
        if let Some(ref violation) = result.strict_violation {
            let _ = writeln!(&mut out, "    Strict violation: {}", violation);
        }
        let categories = result.failure_categories();
        if !categories.is_empty() {
            let _ = writeln!(&mut out, "    Failure categories: {}", categories.join(", "));
        }
        if result.retried && result.is_success() && !campaign.strict {
            let _ = writeln!(&mut out, "    Passed after retry (non-strict mode)");
        }
    }
    let failed_attempts: Vec<&AttemptResult> = campaign
        .attempts
        .iter()
        .filter(|a| !a.result.is_success())
        .collect();
    if !failed_attempts.is_empty() {
        let _ = writeln!(&mut out, "  Failed attempt diagnostics retained:");
        for attempt in failed_attempts {
            let result = &attempt.result;
            let categories = result.failure_categories();
            let _ = writeln!(
                &mut out,
                "    Iteration {}, attempt {}: FAILED (log: {}){}",
                attempt.iteration,
                attempt.attempt,
                result.log_path,
                if categories.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", categories.join(", "))
                }
            );
            if let Some(ref exit) = result.unexpected_exit {
                let _ = writeln!(&mut out, "      unexpected exit: {}", exit);
            }
            if result.timed_out {
                let _ = writeln!(&mut out, "      timed out");
            }
            if result.stalled {
                let _ = writeln!(&mut out, "      stalled");
            }
            if let Some(ref cleanup) = result.cleanup_failure {
                let _ = writeln!(&mut out, "      cleanup failure: {}", cleanup);
            }
            if result.vm_state.is_some() {
                let _ = writeln!(&mut out, "      VM state captured in attempt output");
            }
            for p in &result.panics {
                let _ = writeln!(&mut out, "      panic: {}", p);
            }
            for p in &result.probe_failures {
                let _ = writeln!(&mut out, "      probe failure: {}", p);
            }
            for p in &result.missing_probes {
                let _ = writeln!(&mut out, "      missing probe: {}", p);
            }
            for t in &result.kernel_failed_tests {
                let _ = writeln!(&mut out, "      kernel failed: {}", t);
            }
        }
    }
    let overall = if campaign.is_success() { "PASSED" } else { "FAILED" };
    if campaign.is_success() {
        let _ = writeln!(&mut out, "{}", format!("  OVERALL: {}", overall).bold().green());
    } else {
        let _ = writeln!(&mut out, "{}", format!("  OVERALL: {}", overall).bold().red());
    }
    let _ = writeln!(&mut out, "  Total duration: {:.1}s", campaign.elapsed.as_secs_f64());
    out
}

// DHCP Integration Test

pub fn run_dhcp_test(cfg: &Config, disc: &Discovery, backend: &str, timeout_secs: u64) -> Result<()> {
    let start = Instant::now();
    println!("{} NeoDOS DHCP Integration Test (bridge)", "[*]".bold().cyan());
    println!("  Backend: {}", backend);
    println!();

    if !cfg.neodos_root.join("disk_image.img").exists() {
        anyhow::bail!("disk_image.img not found. Run 'neodev build --image' first.");
    }
    let serial_path = new_serial_log(cfg, "dhcp-bridge")?;
    let _ = std::fs::remove_file(&serial_path);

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

        let disk_image = cfg.neodos_root.join("disk_image.img");
        let vmcfg = VmConfig {
            name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
            efi: true, disk_image: disk_image.clone(), disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
            serial_file: Some(serial_path.clone()), network: NetworkMode::Bridged,
            resolution: cfg.vm_resolution,
            headless: true, gdb: false, gdb_port: 1234, storage_mode: StorageMode::Ahci,
            extra_disks: Vec::new(),
        };

        vbox_backend.ensure_vm(cfg, &vmcfg)?;
        println!("  Starting VM...");
        let backend_ref: &dyn vmm::HypervisorBackend = vbox_backend.as_ref();
        let mut instance = backend_ref.start_headless(cfg, &vmcfg)?;

        run_dhcp_attempt(instance.as_mut(), timeout_secs, &start, &serial_path)
    })();
    // Always restore the real hive, even if the image build or VM start failed.
    let restore = image::restore_hive(cfg);
    merge_with_restore(result, restore)
}

/// Preserve both the test error and a hive-restore error: a failed cleanup must
/// never be hidden by an earlier failure (and vice versa).
fn merge_with_restore(result: Result<()>, restore: Result<()>) -> Result<()> {
    match (result, restore) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(restore_err)) => Err(restore_err),
        (Err(test_err), Ok(())) => Err(test_err),
        (Err(test_err), Err(restore_err)) => Err(test_err.context(format!(
            "also failed to restore the system hive: {restore_err:#}"
        ))),
    }
}

pub fn run_dhcp_test_qemu(cfg: &Config, disc: &Discovery, timeout_secs: u64) -> Result<()> {
    let start = Instant::now();
    println!("{} NeoDOS DHCP Integration Test (QEMU)", "[*]".bold().cyan());
    println!("  Network: user-mode (SLiRP)");
    println!();

    if !cfg.neodos_root.join("disk_image.img").exists() {
        anyhow::bail!("disk_image.img not found. Run 'neodev build --image' first.");
    }
    let serial_path = new_serial_log(cfg, "dhcp-qemu")?;
    let _ = std::fs::remove_file(&serial_path);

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

        let disk_image = cfg.neodos_root.join("disk_image.img");
        let vmcfg = VmConfig {
            name: "NeoDOS".into(), memory_mb: cfg.vm_memory_mb, cpus: cfg.vm_cpus,
            efi: true, disk_image: disk_image.clone(), disk_vdi: cfg.neodos_root.join("disk_image.vdi"),
            serial_file: Some(serial_path.clone()), network: NetworkMode::User,
            resolution: cfg.vm_resolution,
            headless: true, gdb: false, gdb_port: 1234, storage_mode: StorageMode::Ahci,
            extra_disks: Vec::new(),
        };

        println!("  Starting QEMU...");
        let backend_ref: &dyn vmm::HypervisorBackend = backend.as_ref();
        let mut instance = backend_ref.start_headless(cfg, &vmcfg)?;

        run_dhcp_attempt(instance.as_mut(), timeout_secs, &start, &serial_path)
    })();
    // Always restore the real hive, even if the image build or VM start failed.
    let restore = image::restore_hive(cfg);
    merge_with_restore(result, restore)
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
const DHCP_PANIC_MARKERS: &[&str] = &[
    "KERNEL PANIC",
    "[PANIC]",
    "DOUBLE FAULT",
    "GPF:",
    "panic!",
    "BUGCHECK",
];

fn contains_any_marker(text: &str, markers: &[&str]) -> bool {
    text.lines().any(|line| {
        let clean = strip_ansi(line);
        let trimmed = clean.trim();
        markers.contains(&trimmed)
    })
}

fn dhcp_test_complete(text: &str) -> bool {
    contains_any_marker(text, DHCP_COMPLETE_MARKERS)
}

fn dhcp_test_passed(text: &str) -> bool {
    contains_any_marker(text, DHCP_PASSED_MARKERS) && !contains_any_marker(text, DHCP_FAILED_MARKERS)
}

fn dhcp_test_failed(text: &str) -> bool {
    contains_any_marker(text, DHCP_FAILED_MARKERS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DhcpVerdict {
    Passed,
    FailedMarker,
    KernelPanic(String),
    Timeout,
    UnexpectedExit(vmm::VmExit),
    BackendError(String),
    Incomplete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DhcpOutcome {
    verdict: DhcpVerdict,
    cleanup_failure: Option<String>,
}

impl DhcpOutcome {
    fn is_success(&self) -> bool {
        matches!(self.verdict, DhcpVerdict::Passed) && self.cleanup_failure.is_none()
    }

    fn category(&self) -> String {
        if matches!(self.verdict, DhcpVerdict::Passed) && self.cleanup_failure.is_some() {
            return "CLEANUP FAILURE".into();
        }
        match &self.verdict {
            DhcpVerdict::Passed => "PASSED".into(),
            DhcpVerdict::FailedMarker => "FAILED (explicit failure marker)".into(),
            DhcpVerdict::KernelPanic(_) => "KERNEL PANIC".into(),
            DhcpVerdict::Timeout => "TIMEOUT".into(),
            DhcpVerdict::UnexpectedExit(exit) => format!("UNEXPECTED EXIT ({exit})"),
            DhcpVerdict::BackendError(error) => format!("BACKEND ERROR ({error})"),
            DhcpVerdict::Incomplete => "INCOMPLETE".into(),
        }
    }

    fn failure_message(&self) -> Option<String> {
        if self.is_success() {
            return None;
        }
        let mut reason = match &self.verdict {
            DhcpVerdict::Passed => "DHCP test passed but VM cleanup failed".to_string(),
            DhcpVerdict::FailedMarker => "guest reported an explicit DHCP failure marker".to_string(),
            DhcpVerdict::KernelPanic(line) => {
                format!("kernel panic during DHCP test: {line}")
            }
            DhcpVerdict::Timeout => "timed out waiting for DHCP completion".to_string(),
            DhcpVerdict::UnexpectedExit(exit) => {
                format!("VM exited unexpectedly before DHCP completion ({exit})")
            }
            DhcpVerdict::BackendError(error) => format!("backend/serial error: {error}"),
            DhcpVerdict::Incomplete => {
                "DHCP completion marker present without an explicit pass marker".to_string()
            }
        };
        if let Some(ref cleanup) = self.cleanup_failure {
            reason.push_str(&format!("; cleanup failure: {cleanup}"));
        }
        Some(reason)
    }
}

struct DhcpWait {
    outcome: DhcpOutcome,
    output_lines: Vec<String>,
}

fn read_dhcp_serial_into(
    path: &Path,
    offset: &mut u64,
    pending: &mut String,
    output_lines: &mut Vec<String>,
) -> Result<()> {
    let (data, new_offset) = read_serial_since(path, *offset)?;
    *offset = new_offset;
    pending.push_str(&data);
    while let Some(pos) = pending.find('\n') {
        let raw: String = pending.drain(..=pos).collect();
        let clean = strip_ansi(raw.trim_end_matches(['\r', '\n'])).trim().to_string();
        if !clean.is_empty() {
            print_dhcp_serial_line(&clean);
            output_lines.push(clean);
        }
    }
    Ok(())
}

fn first_dhcp_panic(text: &str) -> Option<String> {
    for line in text.lines() {
        let clean = strip_ansi(line);
        if DHCP_PANIC_MARKERS.iter().any(|m| clean.contains(m)) {
            return Some(clean.trim().to_string());
        }
    }
    None
}

fn classify_dhcp_text(text: &str) -> Option<DhcpVerdict> {
    if let Some(line) = first_dhcp_panic(text) {
        Some(DhcpVerdict::KernelPanic(line))
    } else if dhcp_test_failed(text) {
        Some(DhcpVerdict::FailedMarker)
    } else if dhcp_test_complete(text) {
        if dhcp_test_passed(text) {
            Some(DhcpVerdict::Passed)
        } else {
            Some(DhcpVerdict::Incomplete)
        }
    } else {
        None
    }
}

fn wait_for_dhcp_result_with(
    instance: &mut dyn vmm::VmInstance,
    timeout: Duration,
    serial_path: &Path,
    initial_delay: Duration,
    poll_interval: Duration,
) -> DhcpWait {
    let deadline = Instant::now() + timeout;
    let mut output_lines: Vec<String> = Vec::new();
    let mut pending = String::new();
    let mut last_serial_len = 0u64;
    let mut verdict: Option<DhcpVerdict> = None;

    if !initial_delay.is_zero() {
        std::thread::sleep(initial_delay);
    }

    while verdict.is_none() {
        if let Err(e) = read_dhcp_serial_into(
            serial_path,
            &mut last_serial_len,
            &mut pending,
            &mut output_lines,
        ) {
            verdict = Some(DhcpVerdict::BackendError(format!(
                "failed to read DHCP serial log '{}': {e:#}",
                serial_path.display()
            )));
            break;
        }
        let full_text = output_lines.join("\n");
        if let Some(found) = classify_dhcp_text(&full_text) {
            // If the VM exited right as the final marker appeared, do not let
            // a PASS marker hide unexpected termination.
            let exit_check = match instance.wait_timeout(Duration::ZERO) {
                Ok(exit) => exit,
                Err(e) => {
                    verdict = Some(DhcpVerdict::BackendError(format!(
                        "failed to verify VM liveness: {e:#}"
                    )));
                    break;
                }
            };
            verdict = Some(match (found, exit_check) {
                (DhcpVerdict::Passed | DhcpVerdict::Incomplete, Some(exit)) => {
                    DhcpVerdict::UnexpectedExit(exit)
                }
                (found, _) => found,
            });
            break;
        }
        if Instant::now() >= deadline {
            verdict = Some(DhcpVerdict::Timeout);
            break;
        }
        match instance.wait_timeout(Duration::from_millis(100)) {
            Ok(Some(exit)) => {
                if let Err(e) = read_dhcp_serial_into(
                    serial_path,
                    &mut last_serial_len,
                    &mut pending,
                    &mut output_lines,
                ) {
                    verdict = Some(DhcpVerdict::BackendError(format!(
                        "failed to read DHCP serial log '{}' after VM exit: {e:#}",
                        serial_path.display()
                    )));
                    break;
                }
                flush_pending(&mut pending, &mut output_lines);
                let full_text = output_lines.join("\n");
                verdict = Some(
                    classify_dhcp_text(&full_text)
                        .unwrap_or(DhcpVerdict::UnexpectedExit(exit)),
                );
                break;
            }
            Ok(None) => {}
            Err(e) => {
                verdict = Some(DhcpVerdict::BackendError(format!(
                    "failed to wait for VM: {e:#}"
                )));
                break;
            }
        }
        std::thread::sleep(poll_interval);
    }

    // Keep partial chunks: flush them before final classification and only
    // then decide, so an explicit FAIL marker wins over a timeout.
    flush_pending(&mut pending, &mut output_lines);
    let full_text = output_lines.join("\n");
    let mut verdict = verdict.unwrap_or(DhcpVerdict::Timeout);
    if !matches!(verdict, DhcpVerdict::BackendError(_)) {
        if let Some(line) = first_dhcp_panic(&full_text) {
            verdict = DhcpVerdict::KernelPanic(line);
        } else if dhcp_test_failed(&full_text) {
            verdict = DhcpVerdict::FailedMarker;
        } else if matches!(verdict, DhcpVerdict::Timeout | DhcpVerdict::Incomplete)
            && dhcp_test_complete(&full_text)
        {
            verdict = if dhcp_test_passed(&full_text) {
                DhcpVerdict::Passed
            } else {
                DhcpVerdict::Incomplete
            };
        }
    }

    DhcpWait {
        outcome: DhcpOutcome {
            verdict,
            cleanup_failure: None,
        },
        output_lines,
    }
}

fn apply_dhcp_cleanup(outcome: &mut DhcpOutcome, kill_result: Result<()>) {
    if let Err(e) = kill_result {
        let message = format!("failed to stop VM after DHCP test: {e:#}");
        outcome.cleanup_failure = Some(match outcome.cleanup_failure.take() {
            Some(previous) => format!("{previous}; {message}"),
            None => message,
        });
    }
}

fn run_dhcp_attempt(
    instance: &mut dyn vmm::VmInstance,
    timeout_secs: u64,
    start: &Instant,
    serial_path: &Path,
) -> Result<()> {
    println!("  Waiting for DHCP test to complete...");
    let wait = wait_for_dhcp_result_with(
        instance,
        Duration::from_secs(timeout_secs),
        serial_path,
        Duration::from_secs(3),
        Duration::from_millis(300),
    );
    let mut outcome = wait.outcome;
    apply_dhcp_cleanup(&mut outcome, instance.kill());
    let elapsed = start.elapsed();
    println!();
    print_dhcp_test_result(&wait.output_lines, &outcome, elapsed);
    match outcome.failure_message() {
        None => Ok(()),
        Some(reason) => anyhow::bail!(
            "DHCP test failed after {:.1}s: {}",
            elapsed.as_secs_f64(),
            reason
        ),
    }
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

fn render_dhcp_test_result(lines: &[String], outcome: &DhcpOutcome, elapsed: Duration) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "{}", "=".repeat(60));
    let _ = writeln!(&mut out, "{}", "DHCP TEST RESULTS".bold());
    let _ = writeln!(&mut out, "{}", "=".repeat(60));
    let label = outcome.category();
    if outcome.is_success() {
        let _ = writeln!(&mut out, "  {} DHCP test: {}", "[PASS]".bold().green(), label);
    } else if matches!(outcome.verdict, DhcpVerdict::Timeout | DhcpVerdict::BackendError(_)) {
        let _ = writeln!(&mut out, "  {} DHCP test: {}", "[!]".bold().red(), label);
    } else {
        let _ = writeln!(&mut out, "  {} DHCP test: {}", "[FAIL]".bold().red(), label);
    }
    if let Some(ref cleanup) = outcome.cleanup_failure {
        let _ = writeln!(&mut out, "  {} Cleanup failure: {}", "[!]".bold().red(), cleanup);
    }
    let _ = writeln!(&mut out, "  Duration: {:.1}s", elapsed.as_secs_f64());
    let _ = writeln!(&mut out);
    let _ = writeln!(&mut out, "{}", "SERIAL OUTPUT SUMMARY".bold());
    let _ = writeln!(&mut out, "{}", "-".repeat(60));
    for line in lines {
        if line.contains("[DHCPTEST]") {
            let _ = writeln!(&mut out, "  {}", line.trim());
        }
    }
    let _ = writeln!(&mut out);
    if outcome.is_success() {
        let _ = writeln!(&mut out, "{} DHCP INTEGRATION TEST: SUCCESS", "[✓]".bold().green());
    } else {
        let _ = writeln!(&mut out, "{} DHCP INTEGRATION TEST: FAILED", "[✗]".bold().red());
    }
    out
}

fn print_dhcp_test_result(lines: &[String], outcome: &DhcpOutcome, elapsed: Duration) {
    print!("{}", render_dhcp_test_result(lines, outcome, elapsed));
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
    use super::{
        analyze_results, apply_dhcp_cleanup, dhcp_test_complete, dhcp_test_failed,
        dhcp_test_passed, finish_attempt_after_wait, flush_pending, is_stall, merge_with_restore,
        render_attempt_result, render_dhcp_test_result, run_campaign_with_writer, userland_suites_finished,
        wait_for_dhcp_result_with, wait_for_test_completion, AttemptResult, DhcpVerdict,
        TestOptions, TestResult,
    };
    use crate::vmm::{VmExit, VmInstance};
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn result_with(panics: &[&str]) -> TestResult {
        TestResult {
            kernel_tests_passed: true,
            kernel_count: Some(1148),
            kernel_failed_count: None,
            kernel_failed_tests: Vec::new(),
            command_tests_passed: false,
            shell_tests_passed: false,
            panics: panics.iter().map(|p| p.to_string()).collect(),
            probe_failures: Vec::new(),
            missing_probes: Vec::new(),
            skipped_probes: Vec::new(),
            unexpected_exit: None,
            timed_out: false,
            stalled: false,
            cleanup_failure: None,
            strict_violation: None,
            retried: false,
            vm_state: None,
            log_path: String::new(),
        }
    }

    fn test_opts(iterations: u32, stall_retries: u32, strict: bool) -> TestOptions {
        TestOptions {
            storage: crate::vmm::StorageMode::Ahci,
            iterations,
            timeout: 1,
            backend: "mock".into(),
            stall_retries,
            fresh_disk: false,
            strict,
        }
    }

    fn passing_result() -> TestResult {
        analyze_results(&lines(&valid_text())).unwrap()
    }

    fn stalled_result(log: &str) -> TestResult {
        let mut result = passing_result();
        result.stalled = true;
        result.kernel_tests_passed = false;
        result.command_tests_passed = false;
        result.shell_tests_passed = false;
        result.missing_probes = vec!["PACK".into()];
        result.log_path = log.into();
        result
    }

    fn attempt(iter: u32, number: u32, mut result: TestResult) -> AttemptResult {
        if result.log_path.is_empty() {
            result.log_path = format!("/tmp/mock-{iter}-{number}.log");
        }
        AttemptResult {
            iteration: iter,
            attempt: number,
            result,
            elapsed: Duration::from_millis(10),
        }
    }

    struct MockInstance {
        waits: VecDeque<std::result::Result<Option<VmExit>, String>>,
        kill_result: std::result::Result<(), String>,
        kill_calls: Arc<AtomicU32>,
    }

    impl MockInstance {
        fn new() -> Self {
            Self {
                waits: VecDeque::new(),
                kill_result: Ok(()),
                kill_calls: Arc::new(AtomicU32::new(0)),
            }
        }
    }

    impl VmInstance for MockInstance {
        fn serial_path(&self) -> Option<&Path> {
            None
        }

        fn wait_timeout(&mut self, _timeout: Duration) -> anyhow::Result<Option<VmExit>> {
            match self.waits.pop_front() {
                Some(Ok(value)) => Ok(value),
                Some(Err(message)) => anyhow::bail!("{message}"),
                None => Ok(None),
            }
        }

        fn kill(&mut self) -> anyhow::Result<()> {
            self.kill_calls.fetch_add(1, Ordering::SeqCst);
            match &self.kill_result {
                Ok(()) => Ok(()),
                Err(message) => anyhow::bail!("{message}"),
            }
        }

        fn pid(&self) -> Option<u32> {
            Some(4242)
        }
    }

    fn temp_serial(tag: &str, content: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "neodev-test-serial-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("serial.log");
        std::fs::write(&path, content).unwrap();
        path
    }

    fn valid_text() -> String {
        format!(
            "All 1479 kernel tests passed.\nALL_TESTS_COMPLETE\nALL_COMMAND_TESTS_PASSED\nCMDTEST_COMPLETE\nSHELL_TESTS_PASSED\nSHTEST_COMPLETE\n{}",
            required_probe_markers()
        )
    }

    /// All required guest probe PASS markers for tests focused on suite logic.
    fn required_probe_markers() -> String {
        super::REQUIRED_PROBES.iter()
            .flat_map(|p| p.pass_markers.iter())
            .map(|m| format!("{}\n", m))
            .collect()
    }

    #[test]
    fn stall_is_retryable_but_assertion_failure_is_not() {
        let mut stalled = result_with(&[]);
        stalled.stalled = true;
        stalled.missing_probes.push("PACK".into());
        assert!(is_stall(&stalled));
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
            let text = format!("All 1114 kernel tests passed.\nALL_TESTS_COMPLETE\n{cmd}\n{sh}\nCMDTEST_COMPLETE\nSHTEST_COMPLETE\n{}\n",
                required_probe_markers());
            let result = analyze_results(&lines(&text)).unwrap();
            assert!(result.command_tests_passed, "cmd marker: {cmd}");
            assert!(result.shell_tests_passed, "sh marker: {sh}");
            assert!(result.missing_probes.is_empty());
        }
    }

    #[test]
    fn completed_kernel_suite_without_summary_line_fails() {
        // Completion marker alone is not evidence that the kernel suite passed.
        let result = analyze_results(&lines("ALL_TESTS_COMPLETE")).unwrap();
        assert!(!result.kernel_tests_passed);
    }

    #[test]
    fn userland_finish_requires_both_completion_markers_not_prompt() {
        let both = lines("PRUEBA_CMDTEST_COMPLETADA\nPRUEBA_SHTEST_COMPLETADA");
        assert!(userland_suites_finished(&both));
        let only_cmd = lines("PRUEBA_CMDTEST_COMPLETADA");
        assert!(!userland_suites_finished(&only_cmd));
        let prompt = lines("C:\\>");
        assert!(!userland_suites_finished(&prompt));
        let prompt_help = lines("Escriba AYUDA");
        assert!(!userland_suites_finished(&prompt_help));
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
    fn parses_all_passed_summary_with_completion_marker() {
        let result = analyze_results(&[
            "All 685 kernel tests passed.".into(),
            "ALL_TESTS_COMPLETE".into(),
        ]).unwrap();
        assert!(result.kernel_tests_passed);
        assert_eq!(result.kernel_count, Some(685));
        assert_eq!(result.kernel_failed_count, Some(0));
    }

    #[test]
    fn kernel_requires_both_summary_and_completion_marker() {
        let no_complete = analyze_results(&["All 685 kernel tests passed.".into()]).unwrap();
        assert!(!no_complete.kernel_tests_passed);
        let no_summary = analyze_results(&["ALL_TESTS_COMPLETE".into()]).unwrap();
        assert!(!no_summary.kernel_tests_passed);
        for bad in [
            "All bogus kernel tests passed.",
            "All 0 kernel tests passed.",
            "All -1 kernel tests passed.",
        ] {
            let r = analyze_results(&[bad.into(), "ALL_TESTS_COMPLETE".into()]).unwrap();
            assert!(!r.kernel_tests_passed, "accepted bad summary: {bad}");
        }
        let failed_line = analyze_results(&[
            "TEST thing ... FAIL: assertion failed".into(),
            "All 5 kernel tests passed.".into(),
            "ALL_TESTS_COMPLETE".into(),
        ]).unwrap();
        assert!(!failed_line.kernel_tests_passed);
    }

    #[test]
    fn suite_markers_accept_structured_tag_prefix_only() {
        let text = "All 5 kernel tests passed.\nALL_TESTS_COMPLETE\n\
                    [CMDTEST] TODAS_LAS_PRUEBAS_SUPERADAS\n\
                    PRUEBA_CMDTEST_COMPLETADA\n\
                    SHELL_TESTS_PASSED\nSHTEST_COMPLETE\n";
        let mut full = format!("{}{}", text, required_probe_markers());
        let r = analyze_results(&lines(&full)).unwrap();
        assert!(r.command_tests_passed);
        assert!(r.shell_tests_passed);
        full.push_str("[CMDTEST] NOT_TODAS_LAS_PRUEBAS_SUPERADAS\n");
        let r = analyze_results(&lines(&full)).unwrap();
        assert!(r.command_tests_passed, "suffix noise must not break an exact marker line");
        let bad = "All 5 kernel tests passed.\nALL_TESTS_COMPLETE\n\
                   [CMDTEST] TODO TODAS_LAS_PRUEBAS_SUPERADAS\n";
        let r = analyze_results(&lines(bad)).unwrap();
        assert!(!r.command_tests_passed);
    }

    #[test]
    fn structured_markers_require_whole_lines() {
        let mut text = valid_text();
        // Prefix/suffix noise must not satisfy markers.
        text.push_str("NOT_ALL_COMMAND_TESTS_PASSED\n[PACK] PASS manifest/signature/install/corrupt/traversal extra\n");
        let result = analyze_results(&lines(&text)).unwrap();
        assert!(result.is_success(), "duplicate valid markers still present: {:?}", result.missing_probes);
        let mut broken = valid_text().replace(
            "[PACK] PASS manifest/signature/install/corrupt/traversal",
            "NOTE [PACK] PASS manifest/signature/install/corrupt/traversal",
        );
        broken.push_str("CMDTEST_COMPLETE_EXTRA\n");
        let result = analyze_results(&lines(&broken)).unwrap();
        assert!(result.missing_probes.iter().any(|p| p == "PACK"));
        assert!(!result.is_success());
        let result = analyze_results(&lines("All 5 kernel tests passed.\nALL_TESTS_COMPLETE_NOTE\n")).unwrap();
        assert!(!result.kernel_tests_passed);
    }

    #[test]
    fn timeout_unexpected_exit_stall_and_retry_are_never_success() {
        let base = analyze_results(&lines(&valid_text())).unwrap();
        assert!(base.is_success());
        let mut r = analyze_results(&lines(&valid_text())).unwrap();
        r.unexpected_exit = Some("VM exited unexpectedly (exited with code 0)".into());
        assert!(!r.is_success());
        let mut r = analyze_results(&lines(&valid_text())).unwrap();
        r.timed_out = true;
        assert!(!r.is_success());
        let mut r = analyze_results(&lines(&valid_text())).unwrap();
        r.stalled = true;
        assert!(!r.is_success());
        assert!(is_stall(&r));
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

    #[test]
    fn prompt_without_suite_markers_does_not_pass() {
        let result = analyze_results(&lines("All 1479 kernel tests passed.\nC:\\>")).unwrap();
        assert!(!result.command_tests_passed);
        assert!(!result.shell_tests_passed);
        assert!(!result.is_success());
    }

    #[test]
    fn pass_marker_without_completion_marker_is_not_success() {
        let text = format!("All 1479 kernel tests passed.\nALL_COMMAND_TESTS_PASSED\nSHELL_TESTS_PASSED\n{}", required_probe_markers());
        let result = analyze_results(&lines(&text)).unwrap();
        assert!(!result.command_tests_passed);
        assert!(!result.shell_tests_passed);
        assert!(!result.is_success());
    }

    #[test]
    fn probe_failures_fail_overall_even_with_suite_markers() {
        for failure in [
            "[PACK] FAIL install write",
            "[AIO] FAIL read-completion",
            "[STORAGE] FAIL mounts",
            "[WAITTEST] FAIL",
            "[neoinit] test not found or failed: PACKTEST",
            "[neoinit] shell wait FAILED",
            "[tcptest] FAIL",
        ] {
            let mut text = format!(
                "All 1479 kernel tests passed.\nALL_COMMAND_TESTS_PASSED\nCMDTEST_COMPLETE\nSHELL_TESTS_PASSED\nSHTEST_COMPLETE\n{}",
                required_probe_markers()
            );
            text.push_str(failure);
            text.push('\n');
            let result = analyze_results(&lines(&text)).unwrap();
            assert!(!result.probe_failures.is_empty(), "failure not detected: {failure}");
            assert!(!result.is_success(), "overall passed despite: {failure}");
        }
    }

    #[test]
    fn missing_required_probe_marker_fails_overall() {
        let text = "All 1479 kernel tests passed.\nALL_TESTS_COMPLETE\nALL_COMMAND_TESTS_PASSED\nCMDTEST_COMPLETE\nSHELL_TESTS_PASSED\nSHTEST_COMPLETE\n[netsrv] PASS\n";
        let result = analyze_results(&lines(text)).unwrap();
        assert!(result.missing_probes.iter().any(|p| p == "PACK"));
        assert!(!result.is_success());
    }

    #[test]
    fn dhcp_requires_exact_pass_and_rejects_failure_lines() {
        assert!(dhcp_test_complete("DHCPTEST_COMPLETE"));
        assert!(dhcp_test_passed("DHCPTEST_PASSED"));
        assert!(!dhcp_test_passed("[DHCPTEST] DHCPTEST_PASSED"));
        assert!(dhcp_test_failed("DHCPTEST_FAILED"));
        assert!(!dhcp_test_passed("DHCPTEST_PASSED\nDHCPTEST_FAILED"));
    }

    #[test]
    fn stall_with_other_failures_is_not_retryable() {
        let mut r = stalled_result("/tmp/stall.log");
        r.probe_failures.push("[PACK] FAIL install write".into());
        assert!(!is_stall(&r));
        let mut r = stalled_result("/tmp/stall.log");
        r.unexpected_exit = Some("VM exited unexpectedly".into());
        assert!(!is_stall(&r));
        let mut r = stalled_result("/tmp/stall.log");
        r.panics.push("KERNEL PANIC".into());
        assert!(!is_stall(&r));
        let mut r = stalled_result("/tmp/stall.log");
        r.cleanup_failure = Some("kill failed".into());
        assert!(!is_stall(&r));
    }

    #[test]
    fn all_required_probes_and_suites_succeed_and_skips_are_reported() {
        let text = format!(
            "All 1479 kernel tests passed.\nALL_TESTS_COMPLETE\nALL_COMMAND_TESTS_PASSED\nCMDTEST_COMPLETE\nSHELL_TESTS_PASSED\nSHTEST_COMPLETE\n{}[HTTPS-CA] SKIP no server\n",
            required_probe_markers()
        );
        let result = analyze_results(&lines(&text)).unwrap();
        assert!(result.is_success(), "unexpected failure: missing={:?} probes={:?}", result.missing_probes, result.probe_failures);
        assert_eq!(result.skipped_probes.len(), 1);
    }

    #[test]
    fn campaign_prints_one_overall_line_and_no_per_attempt_overall() {
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(1, 0, false),
            |iter, number| Ok(attempt(iter, number, passing_result())),
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.matches("OVERALL:").count(), 1, "output:\n{text}");
        assert!(text.contains("OVERALL: PASSED"));
        assert!(!text.contains("Attempt result: iteration 1, attempt 1\n  OVERALL:"));
        assert_eq!(text.matches("Attempt result:").count(), 1);
        assert!(campaign.is_success());
        assert_eq!(campaign.attempts.len(), 1);
    }

    #[test]
    fn strict_retry_is_failed_in_final_output_and_campaign_status() {
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(1, 1, true),
            |iter, number| {
                let result = if number == 1 {
                    stalled_result("/tmp/attempt-1-failed.log")
                } else {
                    passing_result()
                };
                Ok(attempt(iter, number, result))
            },
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.matches("OVERALL:").count(), 1, "output:\n{text}");
        assert!(text.contains("OVERALL: FAILED"), "output:\n{text}");
        assert!(!text.contains("OVERALL: PASSED"));
        assert!(!campaign.is_success());
        assert_eq!(campaign.attempts.len(), 2);
        assert!(campaign.iterations[0].strict_violation.is_some());
        assert!(!text.contains("Succeeded after retry"));
        assert!(!text.contains("Passed after retry"));
    }

    #[test]
    fn retries_exhausted_never_claim_success_after_retry() {
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(1, 1, false),
            |iter, number| {
                Ok(attempt(
                    iter,
                    number,
                    stalled_result(&format!("/tmp/exhausted-{number}.log")),
                ))
            },
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.matches("OVERALL:").count(), 1);
        assert!(text.contains("OVERALL: FAILED"));
        assert!(!text.contains("Succeeded after retry"));
        assert!(!text.contains("Passed after retry"));
        assert!(!campaign.is_success());
        assert_eq!(campaign.attempts.len(), 2);
        assert!(campaign.attempts.iter().all(|a| a.result.stalled));
    }

    #[test]
    fn prior_failed_attempt_diagnostics_and_logs_are_retained() {
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(1, 1, false),
            |iter, number| {
                let result = if number == 1 {
                    stalled_result("/tmp/prior-attempt-1.log")
                } else {
                    passing_result()
                };
                Ok(attempt(iter, number, result))
            },
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(campaign.is_success());
        assert_eq!(campaign.attempts.len(), 2);
        assert_eq!(
            campaign.attempts[0].result.log_path,
            "/tmp/prior-attempt-1.log"
        );
        assert!(text.contains("/tmp/prior-attempt-1.log"));
        assert!(text.contains("Failed attempt diagnostics retained"));
        assert!(text.contains("stalled"));

        let mut failing = passing_result();
        failing.kernel_tests_passed = false;
        failing.kernel_failed_tests = vec!["rq_one".into()];
        failing.panics = vec!["KERNEL PANIC marker line".into()];
        failing.probe_failures = vec!["[PACK] FAIL install".into()];
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(1, 0, false),
            |iter, number| {
                Ok(attempt(
                    iter,
                    number,
                    if number == 1 {
                        failing.clone()
                    } else {
                        passing_result()
                    },
                ))
            },
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(!campaign.is_success());
        assert_eq!(campaign.attempts.len(), 1);
        assert!(text.contains("KERNEL PANIC marker line"));
        assert!(text.contains("[PACK] FAIL install"));
        assert!(text.contains("rq_one"));
    }

    #[test]
    fn multi_iteration_earlier_retry_still_fails_strict_campaign() {
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(2, 1, true),
            |iter, number| {
                let result = if iter == 1 && number == 1 {
                    stalled_result("/tmp/multi-iter1-attempt1.log")
                } else {
                    passing_result()
                };
                Ok(attempt(iter, number, result))
            },
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(campaign.attempts.len(), 3);
        assert_eq!(campaign.iterations.len(), 2);
        assert!(campaign.iterations[0].strict_violation.is_some());
        assert!(campaign.iterations[1].is_success());
        assert!(!campaign.is_success());
        assert_eq!(text.matches("OVERALL:").count(), 1);
        assert!(text.contains("OVERALL: FAILED"));
        assert!(!text.contains("OVERALL: PASSED"));
        assert!(text.contains("/tmp/multi-iter1-attempt1.log"));
    }

    #[test]
    fn non_strict_retry_can_succeed_but_keeps_attempt_history() {
        let mut output = Vec::new();
        let campaign = run_campaign_with_writer(
            &test_opts(1, 1, false),
            |iter, number| {
                let result = if number == 1 {
                    stalled_result("/tmp/nonstrict-attempt1.log")
                } else {
                    passing_result()
                };
                Ok(attempt(iter, number, result))
            },
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(campaign.is_success());
        assert_eq!(campaign.attempts.len(), 2);
        assert!(campaign.iterations[0].retried);
        assert_eq!(text.matches("OVERALL:").count(), 1);
        assert!(text.contains("OVERALL: PASSED"));
        assert!(text.contains("/tmp/nonstrict-attempt1.log"));
    }

    #[test]
    fn campaign_rejects_zero_iterations() {
        let mut output = Vec::new();
        let error = run_campaign_with_writer(
            &test_opts(0, 0, false),
            |iter, number| Ok(attempt(iter, number, passing_result())),
            &mut output,
        )
        .unwrap_err();
        assert!(error.to_string().contains("iterations"));
    }

    #[test]
    fn any_unexpected_vm_exit_fails_even_with_zero_status() {
        let missing = Path::new("/tmp/neodev-test-missing-serial-file");
        for exit in [VmExit::Exited(0), VmExit::Signaled(9), VmExit::StoppedUnknown] {
            let mut mock = MockInstance::new();
            mock.waits.push_back(Ok(Some(exit)));
            let result = wait_for_test_completion(&mut mock, 5, missing).unwrap();
            let found = result.unexpected_exit.clone().expect("unexpected exit missing");
            assert!(found.contains(&exit.to_string()), "{found} vs {exit}");
            assert!(!result.is_success());
            assert!(result.panics.is_empty());
        }
    }

    #[test]
    fn timeout_stall_and_assertion_categories_are_separate() {
        let missing = Path::new("/tmp/neodev-test-missing-serial-file");
        let mut mock = MockInstance::new();
        let timed_out = wait_for_test_completion(&mut mock, 0, missing).unwrap();
        assert!(timed_out.timed_out);
        assert!(timed_out.panics.is_empty());
        assert!(!timed_out.is_success());
        assert!(timed_out.failure_categories().contains(&"timed_out"));
        assert!(!timed_out.failure_categories().contains(&"kernel_assertion"));

        let stalled = stalled_result("/tmp/stall.log");
        assert!(stalled.stalled);
        assert!(stalled.panics.is_empty());
        assert!(!stalled.is_success());
        assert!(stalled.failure_categories().contains(&"stalled"));
        assert!(!stalled.failure_categories().contains(&"kernel_assertion"));

        let assertion = analyze_results(&lines(
            "TEST rq_one ... FAIL: assertion failed\n\
             2 kernel tests passed, 1 failed.\n\
             ALL_TESTS_COMPLETE",
        ))
        .unwrap();
        assert!(!assertion.kernel_tests_passed);
        assert!(!assertion.timed_out);
        assert!(!assertion.stalled);
        assert!(assertion.panics.is_empty());
        assert!(assertion.failure_categories().contains(&"kernel_assertion"));
        assert!(!assertion.failure_categories().contains(&"stalled"));
    }

    #[test]
    fn kill_failure_is_a_cleanup_failure_never_success() {
        let mut mock = MockInstance::new();
        mock.kill_result = Err("kill exploded".into());
        let result = finish_attempt_after_wait(
            &mut mock,
            Ok(passing_result()),
            Path::new("/tmp/test-cleanup.log"),
        )
        .unwrap();
        assert_eq!(mock.kill_calls.load(Ordering::SeqCst), 1);
        let cleanup = result.cleanup_failure.clone().expect("cleanup failure missing");
        assert!(cleanup.contains("kill exploded"));
        assert!(!result.is_success());
        assert!(result.failure_categories().contains(&"cleanup_failure"));
        assert_eq!(result.log_path, "/tmp/test-cleanup.log");
    }

    #[test]
    fn wait_error_still_kills_vm_and_preserves_both_errors() {
        let mut mock = MockInstance::new();
        mock.waits.push_back(Err("backend wait failed".into()));
        let err = wait_for_test_completion(&mut mock, 1, Path::new("/tmp/missing.log")).unwrap_err();
        assert!(format!("{:#}", err).contains("backend wait failed"));

        let mut mock = MockInstance::new();
        let err = finish_attempt_after_wait(
            &mut mock,
            Err(anyhow::anyhow!("wait failed")),
            Path::new("/tmp/test-wait-error.log"),
        )
        .unwrap_err();
        assert_eq!(mock.kill_calls.load(Ordering::SeqCst), 1);
        assert!(format!("{:#}", err).contains("wait failed"));

        let mut mock = MockInstance::new();
        mock.kill_result = Err("kill also failed".into());
        let err = finish_attempt_after_wait(
            &mut mock,
            Err(anyhow::anyhow!("wait failed")),
            Path::new("/tmp/test-wait-error.log"),
        )
        .unwrap_err();
        assert_eq!(mock.kill_calls.load(Ordering::SeqCst), 1);
        let message = format!("{:#}", err);
        assert!(message.contains("wait failed"));
        assert!(message.contains("kill also failed"));
    }

    #[test]
    fn restore_failure_is_preserved_alongside_original_error() {
        let err = merge_with_restore(
            Err(anyhow::anyhow!("vm test failed")),
            Err(anyhow::anyhow!("hive restore failed")),
        )
        .unwrap_err();
        let message = format!("{:#}", err);
        assert!(message.contains("vm test failed"), "{message}");
        assert!(message.contains("hive restore failed"), "{message}");
        let err = merge_with_restore(Err(anyhow::anyhow!("test only")), Ok(())).unwrap_err();
        assert!(err.to_string().contains("test only"));
        let err = merge_with_restore(Ok(()), Err(anyhow::anyhow!("restore only"))).unwrap_err();
        assert!(err.to_string().contains("restore only"));
        assert!(merge_with_restore(Ok(()), Ok(())).is_ok());
    }

    #[test]
    fn dhcp_fail_marker_is_reported_as_failure_not_timeout() {
        // No trailing newline: pending chunk must be retained and flushed so
        // the explicit FAIL marker beats the deadline.
        let path = temp_serial("dhcp-fail", "DHCPTEST_FAILED");
        let mut mock = MockInstance::new();
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_millis(40),
            &path,
            Duration::ZERO,
            Duration::from_millis(2),
        );
        assert_eq!(wait.outcome.verdict, DhcpVerdict::FailedMarker);
        assert!(!wait.outcome.is_success());
        assert!(wait.output_lines.iter().any(|line| line == "DHCPTEST_FAILED"));
        let rendered = render_dhcp_test_result(&wait.output_lines, &wait.outcome, Duration::from_millis(90));
        assert!(rendered.contains("FAILED (explicit failure marker)"), "{rendered}");
        assert!(!rendered.contains("TIMEOUT"), "{rendered}");
        assert_eq!(rendered.matches("Duration:").count(), 1, "{rendered}");
        assert_eq!(rendered.matches("DHCP INTEGRATION TEST:").count(), 1, "{rendered}");
        assert!(rendered.contains("DHCP INTEGRATION TEST: FAILED"));
    }

    #[test]
    fn dhcp_timeout_is_reported_as_timeout() {
        let path = temp_serial("dhcp-timeout", "");
        let mut mock = MockInstance::new();
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_millis(30),
            &path,
            Duration::ZERO,
            Duration::from_millis(2),
        );
        assert_eq!(wait.outcome.verdict, DhcpVerdict::Timeout);
        let rendered = render_dhcp_test_result(&wait.output_lines, &wait.outcome, Duration::from_millis(30));
        assert!(rendered.contains("DHCP test: TIMEOUT"), "{rendered}");
        assert!(rendered.contains("DHCP INTEGRATION TEST: FAILED"));
        assert_eq!(rendered.matches("Duration:").count(), 1);
        assert_eq!(rendered.matches("DHCP INTEGRATION TEST:").count(), 1);
    }

    #[test]
    fn dhcp_unexpected_exit_preserves_vm_exit_status() {
        for exit in [VmExit::Exited(7), VmExit::Signaled(9)] {
            let path = temp_serial("dhcp-exit", "");
            let mut mock = MockInstance::new();
            mock.waits.push_back(Ok(Some(exit)));
            let wait = wait_for_dhcp_result_with(
                &mut mock,
                Duration::from_secs(1),
                &path,
                Duration::ZERO,
                Duration::from_millis(1),
            );
            assert_eq!(wait.outcome.verdict, DhcpVerdict::UnexpectedExit(exit));
            let message = wait.outcome.failure_message().unwrap();
            assert!(message.contains(&exit.to_string()), "{message}");
            let rendered =
                render_dhcp_test_result(&wait.output_lines, &wait.outcome, Duration::from_millis(5));
            assert!(rendered.contains("UNEXPECTED EXIT"), "{rendered}");
            assert!(rendered.contains(&exit.to_string()), "{rendered}");
            assert!(rendered.contains("DHCP INTEGRATION TEST: FAILED"));
        }
    }

    #[test]
    fn dhcp_cleanup_failure_fails_even_after_pass_marker() {
        let path = temp_serial("dhcp-cleanup", "DHCPTEST_PASSED\nDHCPTEST_COMPLETE\n");
        let mut mock = MockInstance::new();
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_secs(1),
            &path,
            Duration::ZERO,
            Duration::from_millis(1),
        );
        assert_eq!(wait.outcome.verdict, DhcpVerdict::Passed);
        assert!(wait.outcome.is_success());
        let mut outcome = wait.outcome;
        apply_dhcp_cleanup(&mut outcome, Err(anyhow::anyhow!("poweroff failed")));
        assert!(!outcome.is_success());
        assert_eq!(outcome.category(), "CLEANUP FAILURE");
        assert!(outcome
            .failure_message()
            .unwrap()
            .contains("poweroff failed"));
        let rendered = render_dhcp_test_result(&wait.output_lines, &outcome, Duration::from_millis(10));
        assert!(rendered.contains("CLEANUP FAILURE"), "{rendered}");
        assert!(rendered.contains("DHCP INTEGRATION TEST: FAILED"));
        assert_eq!(rendered.matches("Duration:").count(), 1);
        assert_eq!(rendered.matches("DHCP INTEGRATION TEST:").count(), 1);
    }

    #[test]
    fn dhcp_backend_and_serial_errors_are_not_timeouts() {
        let path = temp_serial("dhcp-wait-error", "");
        let mut mock = MockInstance::new();
        mock.waits.push_back(Err("wait backend exploded".into()));
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_secs(1),
            &path,
            Duration::ZERO,
            Duration::from_millis(1),
        );
        assert!(
            matches!(&wait.outcome.verdict, DhcpVerdict::BackendError(message) if message.contains("wait backend exploded")),
            "{:?}",
            wait.outcome.verdict
        );
        assert!(!wait.outcome.is_success());

        let path = temp_serial("dhcp-read-error", "");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let mut mock = MockInstance::new();
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_millis(50),
            &path,
            Duration::ZERO,
            Duration::from_millis(1),
        );
        assert!(
            matches!(&wait.outcome.verdict, DhcpVerdict::BackendError(message) if message.contains("failed to read DHCP serial log")),
            "{:?}",
            wait.outcome.verdict
        );
        assert!(!wait.outcome.is_success());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
    #[test]
    fn failed_attempt_renders_captured_all_vcpu_state() {
        let mut result = result_with(&[]);
        result.kernel_tests_passed = false;
        result.timed_out = true;
        result.vm_state = Some("CPU#0\nRIP=0x401000\nCPU#7\nRIP=0x402000".into());
        let rendered = render_attempt_result(&attempt(1, 1, result));
        assert!(rendered.contains("VM state (all vCPUs) captured at failure"));
        assert!(rendered.contains("CPU#7"));
        assert!(rendered.contains("RIP=0x402000"));
    }


    #[test]
    fn completion_marker_followed_by_vm_exit_is_not_success() {
        let path = temp_serial("completion-exit", &valid_text());
        let mut mock = MockInstance::new();
        // First wait_timeout(100ms) -> no exit; liveness check at completion
        // sees an unexpected exit.
        mock.waits.push_back(Ok(None));
        mock.waits.push_back(Ok(Some(VmExit::Exited(0))));
        let result = wait_for_test_completion(&mut mock, 2, &path).unwrap();
        assert!(result.unexpected_exit.is_some());
        assert!(!result.is_success());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dhcp_pass_marker_before_kernel_panic_fails_as_panic() {
        let path = temp_serial(
            "dhcp-panic",
            "DHCPTEST_PASSED\nDHCPTEST_COMPLETE\nKERNEL PANIC: injected\n",
        );
        let mut mock = MockInstance::new();
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_secs(1),
            &path,
            Duration::ZERO,
            Duration::from_millis(1),
        );
        assert!(matches!(wait.outcome.verdict, DhcpVerdict::KernelPanic(_)));
        assert!(!wait.outcome.is_success());
        let rendered = render_dhcp_test_result(&wait.output_lines, &wait.outcome, Duration::from_millis(5));
        assert!(rendered.contains("KERNEL PANIC"), "{rendered}");
        assert!(rendered.contains("DHCP INTEGRATION TEST: FAILED"), "{rendered}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dhcp_pass_marker_followed_by_exit_is_unexpected_exit() {
        let path = temp_serial(
            "dhcp-pass-exit",
            "DHCPTEST_PASSED\nDHCPTEST_COMPLETE\n",
        );
        let mut mock = MockInstance::new();
        // Liveness check right after classifying the pass marker sees an exit.
        mock.waits.push_back(Ok(Some(VmExit::Exited(1))));
        let wait = wait_for_dhcp_result_with(
            &mut mock,
            Duration::from_secs(1),
            &path,
            Duration::ZERO,
            Duration::from_millis(1),
        );
        assert_eq!(wait.outcome.verdict, DhcpVerdict::UnexpectedExit(VmExit::Exited(1)));
        assert!(!wait.outcome.is_success());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

}
