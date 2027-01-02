mod automation;
mod build;
mod check_deps;
mod clean;
mod config;
mod discovery;
mod durability;
mod image;
mod neodisk_test;
mod nem;
mod nem_elf;
mod nem_pack;
mod nlt_layout;
mod nxe_meta;
mod rdp;
mod report;
mod run;
mod test_;
mod vmm;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use colored::*;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "neodev", about = "NeoDOS Development Tool", version, long_about = "Unified build, image, run, test, and CI toolchain for the NeoDOS ecosystem")]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Path to NeoDOS project root (auto-detected from cwd or NEODOS_PATH env)
    #[arg(long, global = true)]
    neodos_path: Option<PathBuf>,

    /// Path to neodev config file
    #[arg(long, global = true)]
    config: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Build NeoDOS components
    #[command(visible_alias = "b")]
    Build {
        /// Build only the kernel
        #[arg(long)]
        kernel: bool,
        /// Build only the bootloader
        #[arg(long)]
        bootloader: bool,
        /// Build user binaries (NXE)
        #[arg(long)]
        userbin: bool,
        /// Build NXL shared libraries
        #[arg(long)]
        nxl: bool,
        /// Build NEM drivers
        #[arg(long)]
        nem: bool,
        /// Build everything (default)
        #[arg(long)]
        all: bool,
        /// Build kernel + bootloader only (quick build)
        #[arg(long)]
        quick: bool,
        /// Generate disk image after build
        #[arg(long)]
        image: bool,
        /// NeoDOS partition size in MB (default: [project] neodos_size_mb)
        #[arg(long)]
        neodos_size: Option<u64>,
        /// NE2 filesystem blocks (default: neodos_size * 256 = 100 MB at 4 KB/block)
        #[arg(long)]
        neodos_blocks: Option<u64>,
        /// Enable boot-time user-mode tests (EnableTests=1 in the SYSTEM hive)
        #[arg(long)]
        enable_tests: bool,
        /// Also enable the network test (EnableNetworkTest=1)
        #[arg(long)]
        enable_network_test: bool,
    },
    /// Create disk images (NE2, ESP, GPT)
    #[command(visible_alias = "i")]
    Image {
        /// Output disk image path
        #[arg(long, default_value = "disk_image.img")]
        output: PathBuf,
        /// ESP size in MB (default: [project] esp_size_mb)
        #[arg(long)]
        esp_size: Option<u64>,
        /// NeoDOS partition size in MB (default: [project] neodos_size_mb)
        #[arg(long)]
        neodos_size: Option<u64>,
        /// NE2 filesystem blocks (default: neodos_size * 256 = 100 MB at 4 KB/block)
        #[arg(long)]
        blocks: Option<u64>,
        /// Label for the NE2 volume
        #[arg(long, default_value = "NEODOS")]
        label: String,
        /// Skip build — use existing artifacts
        #[arg(long)]
        no_build: bool,
        /// Enable boot-time user-mode tests (EnableTests=1 in the SYSTEM hive)
        #[arg(long)]
        enable_tests: bool,
        /// Also enable the network test (EnableNetworkTest=1)
        #[arg(long)]
        enable_network_test: bool,
    },
    /// Run NeoDOS in a VM
    #[command(visible_alias = "r")]
    Run {
        /// Storage controller: ahci, ata, nvme, virtio
        #[arg(long, default_value = "ahci")]
        storage: String,
        /// Network mode: user, tap, bridge, none (default: [vm] network)
        #[arg(long)]
        net: Option<String>,
        /// Enable KVM acceleration (QEMU only)
        #[arg(long)]
        kvm: bool,
        /// Enable GDB server on :1234
        #[arg(long)]
        gdb: bool,
        /// BDM mode (persistent OVMF vars, QEMU only)
        #[arg(long)]
        bdm: bool,
        /// Headless mode (no display). Overrides the backend config; use
        /// `--headless=false` to force a GUI when the config says headless.
        #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
        headless: Option<bool>,
        /// Serial output to file instead of stdio
        #[arg(long)]
        serial: Option<String>,
        /// Guest display resolution: WIDTHxHEIGHT (e.g. 1024x768), "none"
        /// (disable GOP for serial-fallback testing), or "default".
        /// Overrides [vm] resolution.
        #[arg(long, value_name = "SPEC")]
        resolution: Option<String>,
        /// Hypervisor backend (default from config)
        #[arg(long)]
        backend: Option<String>,
    },
    /// Connect to the VM's RDP (VRDE) endpoint with a local client
    Rdp {
        /// RDP host (default: [virtualbox] vrde_address; wildcard -> 127.0.0.1)
        #[arg(long)]
        host: Option<String>,
        /// RDP port (default: [virtualbox] vrde_port)
        #[arg(long)]
        port: Option<u16>,
        /// RDP username
        #[arg(long, default_value = "neodos")]
        user: String,
        /// RDP password (VirtualBox VRDE usually ignores it)
        #[arg(long, default_value = ".")]
        password: String,
        /// Client width in pixels
        #[arg(long, default_value_t = 1024)]
        width: u32,
        /// Client height in pixels
        #[arg(long, default_value_t = 768)]
        height: u32,
        /// Client: auto, sdl-freerdp, xfreerdp, remmina-flatpak, or a command path
        #[arg(long, default_value = "auto")]
        client: String,
        /// Print the client command instead of running it
        #[arg(long)]
        print: bool,
    },
    /// Run automated tests
    #[command(visible_alias = "t")]
    Test {
        /// Storage controller: ahci, ata, virtio
        #[arg(long, default_value = "ahci")]
        storage: String,
        /// Enable KVM acceleration (QEMU only)
        #[arg(long)]
        kvm: bool,
        /// Number of iterations
        #[arg(long, default_value_t = 1)]
        iterations: u32,
        /// Test timeout in seconds
        #[arg(long, default_value_t = 180)]
        timeout: u64,
        /// Retry a stalled iteration (no serial progress) up to N times.
        /// Default 0: a stall fails the run instead of masking a real hang.
        #[arg(long, default_value_t = 0)]
        stall_retries: u32,
        /// Reuse the current disk_image.img instead of rebuilding it before
        /// every iteration (tests leave the volume mutated)
        #[arg(long)]
        keep_disk: bool,
        /// Guest display resolution: WIDTHxHEIGHT (e.g. 1024x768), "none"
        /// (disable GOP for serial-fallback testing), or "default".
        /// Overrides [vm] resolution.
        #[arg(long, value_name = "SPEC")]
        resolution: Option<String>,
        /// Hypervisor backend (default from config)
        #[arg(long)]
        backend: Option<String>,
    },
    /// QEMU reset/remount durability test (#975)
    Durability {
        /// Storage controller: ahci or nvme
        #[arg(long, default_value = "ahci")]
        storage: String,
        /// Timeout in seconds for each boot/command
        #[arg(long, default_value_t = 180)]
        timeout: u64,
        /// Hypervisor backend (qemu only)
        #[arg(long)]
        backend: Option<String>,
        /// Keep the disk image after the test (the file is removed on success)
        #[arg(long)]
        keep_disk: bool,
    },
    /// New-disk format test through the neodisk binary
    NeodiskTest {
        /// Timeout in seconds
        #[arg(long, default_value_t = 240)]
        timeout: u64,
        /// Hypervisor backend (qemu only)
        #[arg(long)]
        backend: Option<String>,
    },
    /// Run DHCP integration test
    Dhcp {
        /// VirtualBox backend (default from config)
        #[arg(long)]
        backend: Option<String>,
        /// Test timeout in seconds
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
    /// Clean build artifacts
    #[command(visible_alias = "c")]
    Clean {
        /// Clean everything
        #[arg(long)]
        all: bool,
        /// Clean kernel only
        #[arg(long)]
        kernel: bool,
        /// Clean bootloader only
        #[arg(long)]
        bootloader: bool,
        /// Clean user binaries only
        #[arg(long)]
        userbin: bool,
        /// Clean NXL libraries only
        #[arg(long)]
        nxl: bool,
        /// Clean NEM drivers only
        #[arg(long)]
        nem: bool,
        /// Clean images only
        #[arg(long)]
        images: bool,
    },
    /// Show project configuration
    #[command(visible_alias = "cfg")]
    Config,
    /// List discovered projects
    #[command(visible_alias = "ls")]
    List,
    /// Build NXP packages
    Nxp {
        /// Build NXP for all discovered user binaries
        #[arg(long)]
        all: bool,
        /// Build NXP for a specific user binary
        name: Option<String>,
    },
    /// Check cross-subsystem dependencies
    #[command(visible_alias = "deps")]
    CheckDeps,

    /// Generate `.note.neodos` metadata from a Cargo.toml
    #[command(visible_alias = "meta")]
    NxeMeta {
        /// Crate directory or Cargo.toml path
        path: PathBuf,
        /// Write the raw ELF note blob to this file
        #[arg(long)]
        blob: Option<PathBuf>,
        /// Inject (or refresh) the note in an existing ELF (.nxe)
        #[arg(long)]
        inject: Option<PathBuf>,
        /// Target architecture recorded in the note
        #[arg(long, default_value = "x86_64")]
        arch: String,
    },

    /// Send commands to NeoDOS shell (automation)
    #[command(visible_alias = "s")]
    Shell {
        #[command(subcommand)]
        action: ShellAction,
    },

    /// Manage NeoDOS virtual machines
    Vm {
        #[command(subcommand)]
        action: VmAction,
    },
}

#[derive(Subcommand)]
enum ShellAction {
    /// Send a single command to the shell
    Send {
        /// Command to send (e.g. "ipconfig")
        command: String,
        /// Do not press Enter after the command
        #[arg(long)]
        no_enter: bool,
        /// Wait for shell prompt after sending (in seconds, 0 = no wait)
        #[arg(long, default_value_t = 5)]
        wait: u64,
        /// Hypervisor backend
        #[arg(long)]
        backend: Option<String>,
    },
    /// Execute commands from a script file (one command per line)
    Script {
        /// Path to script file
        script: std::path::PathBuf,
        /// Wait for shell prompt between commands (in seconds)
        #[arg(long, default_value_t = 5)]
        wait: u64,
        /// Timeout per command in seconds
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// Hypervisor backend
        #[arg(long)]
        backend: Option<String>,
    },
    /// Wait for a pattern to appear in serial output
    Wait {
        /// Pattern to look for in serial output
        pattern: String,
        /// Timeout in seconds
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Serial output file path
        #[arg(long)]
        serial: Option<String>,
    },
    /// Wait for NeoDOS boot to complete
    Boot {
        /// Timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Serial output file path
        #[arg(long)]
        serial: Option<String>,
    },
}

#[derive(Subcommand)]
enum VmAction {
    /// Start the VM
    Start {
        #[arg(long)]
        backend: Option<String>,
        #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
        headless: Option<bool>,
        #[arg(long)]
        net: Option<String>,
    },
    /// Stop the VM (ACPI shutdown)
    Stop {
        #[arg(long)]
        backend: Option<String>,
    },
    /// Reset the VM
    Reset {
        #[arg(long)]
        backend: Option<String>,
    },
    /// Show VM status
    Status {
        #[arg(long)]
        backend: Option<String>,
    },
    /// Create/recreate the VM
    Create {
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        net: Option<String>,
    },
    /// Delete the VM
    Delete {
        #[arg(long)]
        backend: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let is_rdp = matches!(&cli.command, Commands::Rdp { .. });
    let neodos_root = if is_rdp {
        // `neodev rdp` usually runs on the display host (the laptop), which
        // may not have a NeoDOS checkout. Fall back to the current directory
        // so global config and `--config` still apply.
        resolve_neodos_root(cli.neodos_path.clone())
            .or_else(|_| std::env::current_dir().context("Could not determine current directory"))
    } else {
        Ok(resolve_neodos_root(cli.neodos_path)?)
    }?;
    let cfg = config::Config::load(&neodos_root, cli.config.as_deref())?;

    if let Commands::Rdp { host, port, user, password, width, height, client, print } = &cli.command {
        return rdp::run(&cfg, &rdp::RdpOptions {
            host: host.clone(),
            port: *port,
            user: user.clone(),
            password: password.clone(),
            width: *width,
            height: *height,
            client: client.clone(),
            print: *print,
        });
    }

    let disc = discovery::discover(&cfg)?;

    match &cli.command {
        Commands::Build { kernel, bootloader, userbin, nxl, nem, all, quick, image, neodos_size, neodos_blocks, enable_tests, enable_network_test } =>
            cmd_build(&cfg, &disc, *kernel, *bootloader, *userbin, *nxl, *nem, *all, *quick, *image, *neodos_size, *neodos_blocks, *enable_tests, *enable_network_test),
        Commands::Image { output, esp_size, neodos_size, blocks, label, no_build, enable_tests, enable_network_test } =>
            cmd_image(&cfg, &disc, output, *esp_size, *neodos_size, *blocks, label, *no_build, *enable_tests, *enable_network_test),
        Commands::Run { storage, net, kvm, gdb, bdm, headless, serial, resolution, backend } =>
            cmd_run(&cfg, storage, net.as_deref(), *kvm, *gdb, *bdm, *headless, resolution.as_deref(), serial.as_deref(), backend.as_deref()),
        Commands::Rdp { .. } => unreachable!("RDP is dispatched before project discovery"),
        Commands::Test { storage, kvm, iterations, timeout, stall_retries, keep_disk, resolution, backend } =>
            cmd_test(&cfg, &disc, storage, *kvm, *iterations, *timeout, *stall_retries, *keep_disk, resolution.as_deref(), backend.as_deref()),
        Commands::Durability { storage, timeout, backend, keep_disk } =>
            durability::run(&cfg, &disc, storage, *timeout, backend.as_deref(), *keep_disk),
        Commands::NeodiskTest { timeout, backend } =>
            neodisk_test::run(&cfg, &disc, *timeout, backend.as_deref()),
        Commands::Dhcp { backend, timeout } =>
            cmd_dhcp(&cfg, &disc, backend.as_deref(), *timeout),
        Commands::Clean { all, kernel, bootloader, userbin, nxl, nem, images } =>
            cmd_clean(&cfg, &disc, *all, *kernel, *bootloader, *userbin, *nxl, *nem, *images),
        Commands::Config => cmd_config(&cfg),
        Commands::List => cmd_list(&cfg),
        Commands::Nxp { all, name } => cmd_nxp(&cfg, &disc, *all, name.as_deref()),
        Commands::CheckDeps => cmd_check_deps(&cfg),
        Commands::NxeMeta { path, blob, inject, arch } => cmd_nxe_meta(path, blob.as_deref(), inject.as_deref(), arch),
        Commands::Shell { action } => cmd_shell(&cfg, &disc, action),
        Commands::Vm { action } => cmd_vm(&cfg, action),
    }
}

fn resolve_neodos_root(cli_path: Option<PathBuf>) -> Result<PathBuf> {
    // Priority: 1) CLI arg, 2) NEODOS_PATH env, 3) auto-detect from cwd
    if let Some(path) = cli_path {
        let path = std::fs::canonicalize(&path)
            .context("Invalid --neodos-path: directory not found")?;
        return Ok(path);
    }

    if let Ok(path) = std::env::var("NEODOS_PATH") {
        let path = std::fs::canonicalize(&path)?;
        return Ok(path);
    }

    // Auto-detect: walk up from cwd looking for neodos-kernel/Cargo.toml
    let mut dir = std::env::current_dir()?;
    loop {
        if dir.join("neodos-kernel").join("Cargo.toml").exists() {
            return Ok(dir);
        }
        if !dir.pop() {
            anyhow::bail!(
                "Could not locate NeoDOS project root.\n\
                 Use --neodos-path <path>, set NEODOS_PATH, or run from within the project tree."
            );
        }
    }
}

fn record_build_step(result: Result<bool>, label: &str, failures: &mut Vec<String>) {
    match result {
        Ok(true) => {}
        Ok(false) => failures.push(label.to_string()),
        Err(err) => failures.push(format!("{label} ({err:#})")),
    }
}

fn record_build_items(result: Result<Vec<(String, bool)>>, label: &str, failures: &mut Vec<String>) {
    match result {
        Ok(items) => {
            for (name, ok) in items {
                if !ok {
                    failures.push(format!("{label}:{name}"));
                }
            }
        }
        Err(err) => failures.push(format!("{label} ({err:#})")),
    }
}

fn bail_if_failures(failures: Vec<String>) -> Result<()> {
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("BUILD FAILED: {}", failures.join(", "))
    }
}

#[allow(clippy::too_many_arguments)] // CLI dispatch: one flag per argument
fn cmd_build(
    cfg: &config::Config, disc: &discovery::Discovery,
    kernel: bool, bootloader: bool, userbin: bool, nxl: bool, nem: bool,
    all: bool, quick: bool, image: bool, neodos_size: Option<u64>, neodos_blocks: Option<u64>,
    enable_tests: bool, enable_network_test: bool,
) -> Result<()> {
    println!("{} NeoDOS Build", "[*]".bold().cyan());
    println!();

    if all || (!kernel && !bootloader && !userbin && !nxl && !nem && !quick) {
        let report = match build::build_all(cfg, disc) {
            Ok(report) => report,
            Err(err) => {
                println!();
                println!("{} BUILD FAILED", "[✗]".bold().red());
                return Err(err);
            }
        };
        report::print_build_report(&report);
        bail_if_failures(report.failures())?;
        if image {
            cmd_image(cfg, disc, &cfg.neodos_root.join("disk_image.img"),
                      None, neodos_size, neodos_blocks, "NEODOS", true,
                      enable_tests, enable_network_test)?;
        }
        return Ok(());
    }

    if quick {
        build::ensure_targets(cfg)?;
        let mut failures = Vec::new();
        record_build_step(build::build_kernel(cfg, disc), "kernel", &mut failures);
        record_build_step(build::build_bootloader(cfg, disc), "bootloader", &mut failures);
        bail_if_failures(failures)?;
        if image {
            // #21: `no_build = false` makes image generation refresh its build
            // inputs (NLT + NEM drivers) so a quick image never ships a stale
            // driver (NeoDOS #491: stale rtc.nem without EVENT_RTC_WRITE).
            cmd_image(cfg, disc, &cfg.neodos_root.join("disk_image.img"),
                      None, neodos_size, neodos_blocks, "NEODOS", false,
                      enable_tests, enable_network_test)?;
        }
        return Ok(());
    }

    build::ensure_targets(cfg)?;
    let mut failures = Vec::new();

    if kernel {
        record_build_step(build::build_kernel(cfg, disc), "kernel", &mut failures);
    }
    if bootloader {
        record_build_step(build::build_bootloader(cfg, disc), "bootloader", &mut failures);
    }
    if userbin {
        // `embed_catalogs!` includes the generated .nlt at compile time, so
        // refresh them before building the NXEs.
        build::compile_nlt_files(cfg)?;
        record_build_items(build::build_user_bins(cfg, disc), "userbin", &mut failures);
    }
    if nxl {
        record_build_items(build::build_nxl_libs(disc), "nxl", &mut failures);
    }
    if nem {
        record_build_items(build::build_nem_drivers(disc), "nem", &mut failures);
    }

    bail_if_failures(failures)?;
    if image {
        // #21: refresh image build inputs (NLT + NEM drivers) so partial builds
        // do not fall back to stale gitignored NEM drivers.
        cmd_image(cfg, disc, &cfg.neodos_root.join("disk_image.img"),
                  None, neodos_size, neodos_blocks, "NEODOS", false,
                  enable_tests, enable_network_test)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // CLI dispatch: one flag per argument
fn cmd_image(
    cfg: &config::Config, disc: &discovery::Discovery,
    output: &Path, esp_size: Option<u64>, neodos_size: Option<u64>,
    blocks: Option<u64>, label: &str, no_build: bool,
    enable_tests: bool, enable_network_test: bool,
) -> Result<()> {
    println!("{} NeoDOS Image Generation", "[*]".bold().cyan());
    println!();

    let (esp_size, neodos_size, blocks) =
        resolve_image_sizes(cfg, esp_size, neodos_size, blocks);
    let mut image_cfg = cfg.clone();
    image_cfg.esp_size_mb = esp_size;
    image_cfg.neodos_size_mb = neodos_size;
    let cfg = &image_cfg;

    if !no_build {
        println!("  Compiling NLT translation files...");
        build::compile_nlt_files(cfg)?;

        if !cfg.neodos_root.join("kernel.elf").exists()
            || !cfg.neodos_root.join("bootloader.efi").exists()
        {
            println!("  Building kernel and bootloader first...");
            if !build::build_kernel(cfg, disc)? {
                anyhow::bail!("Kernel build failed");
            }
            if !build::build_bootloader(cfg, disc)? {
                anyhow::bail!("Bootloader build failed");
            }
        }

        for artifact in ["kernel.elf", "bootloader.efi"] {
            let path = cfg.neodos_root.join(artifact);
            if !path.is_file() {
                anyhow::bail!("Required build artifact missing after build: {}", path.display());
            }
        }
    }

    image::generate_registry_hive(cfg, enable_tests, enable_network_test)?;
    image::generate_software_hive(cfg)?;
    image::generate_user_hive(cfg)?;
    let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");
    image::build_ne2_image(cfg, disc, &fs_image, label, blocks, !no_build)?;
    let esp_image = image::create_esp_image(cfg)?;
    image::create_gpt_image(cfg, &esp_image, &fs_image, output)?;

    if esp_image.exists() {
        let _ = std::fs::remove_file(&esp_image);
    }

    println!();
    println!("{} Disk image ready: {}", "[✓]".bold().green(), output.display());
    println!("  Next: neodev run");
    Ok(())
}

#[allow(clippy::too_many_arguments)] // CLI dispatch: one flag per argument
fn cmd_run(
    cfg: &config::Config,
    storage_str: &str, net_str: Option<&str>, kvm: bool, gdb: bool, bdm: bool,
    headless: Option<bool>, resolution: Option<&str>, serial: Option<&str>, backend: Option<&str>,
) -> Result<()> {
    let storage = match storage_str {
        "ahci" => run::StorageMode::Ahci,
        "ata" => run::StorageMode::Ata,
        "nvme" => run::StorageMode::Nvme,
        "virtio" => run::StorageMode::Virtio,
        _ => anyhow::bail!("Unknown storage mode: {}. Use: ahci, ata, nvme, virtio", storage_str),
    };

    // CLI boolean flags are overrides: they can only turn a feature on, so the
    // config file keeps working as the default source of truth.
    let mut cfg = cfg.clone();
    if kvm {
        cfg.qemu_kvm = true;
    }
    if bdm {
        cfg.qemu_bdm = true;
    }
    if let Some(spec) = resolution {
        cfg.vm_resolution = config::Resolution::parse(spec)?;
    }

    let net = parse_net_mode(net_str.unwrap_or(&cfg.vm_network))?;

    let actual_backend = backend.unwrap_or(&cfg.vm_backend);

    let opts = run::RunOptions {
        storage, net, gdb, headless: effective_headless(headless, &cfg, actual_backend),
        serial_file: serial.map(|s| s.to_string()),
        backend: actual_backend.to_string(),
    };

    run::run_vm(&cfg, &opts)
}

fn parse_net_mode(net_str: &str) -> Result<run::NetMode> {
    match net_str.to_ascii_lowercase().as_str() {
        "user" | "nat" => Ok(run::NetMode::User),
        "tap" => Ok(run::NetMode::Tap),
        "bridge" | "bridged" => Ok(run::NetMode::Bridge),
        "none" | "disabled" => Ok(run::NetMode::None),
        _ => anyhow::bail!(
            "Unknown net mode: {}. Use: user, tap, bridge, none",
            net_str
        ),
    }
}

/// Map a parsed CLI network mode to the spelling understood by
/// `vmm::vmcfg_from_config_net`, so `vm start/create --net` behaves like `run`.
fn net_mode_config_value(mode: run::NetMode) -> &'static str {
    match mode {
        run::NetMode::User => "user",
        run::NetMode::Tap | run::NetMode::Bridge => "bridged",
        run::NetMode::None => "none",
    }
}

/// Resolve image sizes: an explicit CLI value wins, otherwise the project
/// defaults apply. When `--blocks` is omitted the NE2 filesystem is sized from
/// the partition size (4 KB blocks), so `--neodos-size` is never silently
/// ignored.
fn resolve_image_sizes(
    cfg: &config::Config,
    esp_size: Option<u64>,
    neodos_size: Option<u64>,
    blocks: Option<u64>,
) -> (u64, u64, u64) {
    let esp_size = esp_size.unwrap_or(cfg.esp_size_mb);
    let neodos_size = neodos_size.unwrap_or(cfg.neodos_size_mb);
    let blocks = blocks.unwrap_or_else(|| neodos_size.saturating_mul(256));
    (esp_size, neodos_size, blocks)
}

/// Resolve the display mode: an explicit CLI value always wins; otherwise the
/// `[virtualbox] headless` setting applies to the VirtualBox backend only.
fn effective_headless(cli: Option<bool>, cfg: &config::Config, backend: &str) -> bool {
    cli.unwrap_or(backend == "virtualbox" && cfg.vbox_headless)
}

#[allow(clippy::too_many_arguments)] // CLI dispatch: one flag per argument
fn cmd_test(
    cfg: &config::Config,
    disc: &discovery::Discovery,
    storage_str: &str, kvm: bool, iterations: u32, timeout: u64, stall_retries: u32, keep_disk: bool,
    resolution: Option<&str>, backend: Option<&str>,
) -> Result<()> {
    use vmm::StorageMode;
    let storage = match storage_str {
        "ahci" => StorageMode::Ahci,
        "ata" => StorageMode::Ata,
        "nvme" => StorageMode::Nvme,
        "virtio" => StorageMode::Virtio,
        _ => anyhow::bail!("Unknown storage mode: {}. Use: ahci, ata, nvme, virtio", storage_str),
    };

    let mut cfg = cfg.clone();
    if kvm {
        cfg.qemu_kvm = true;
    }
    if let Some(spec) = resolution {
        cfg.vm_resolution = config::Resolution::parse(spec)?;
    }
    let actual_backend = backend.unwrap_or(&cfg.vm_backend);

    let opts = test_::TestOptions {
        storage, iterations, timeout,
        backend: actual_backend.to_string(),
        stall_retries,
        fresh_disk: !keep_disk,
    };

    let result = test_::run_tests(&cfg, disc, &opts)?;
    if !result.kernel_tests_passed
        || !result.command_tests_passed
        || !result.shell_tests_passed
        || !result.panics.is_empty()
    {
        anyhow::bail!("Tests failed");
    }
    Ok(())
}

fn cmd_dhcp(
    cfg: &config::Config, disc: &discovery::Discovery,
    backend: Option<&str>, timeout: u64,
) -> Result<()> {
    let actual_backend = backend.unwrap_or(&cfg.vm_backend);
    println!("{} NeoDOS DHCP Integration Test", "[*]".bold().cyan());
    println!("  Backend: {}", actual_backend);
    println!("  Timeout: {}s", timeout);
    println!();

    if actual_backend == "qemu" {
        test_::run_dhcp_test_qemu(cfg, disc, timeout)?;
    } else if actual_backend == "virtualbox" {
        test_::run_dhcp_test(cfg, disc, actual_backend, timeout)?;
    } else {
        anyhow::bail!(
            "DHCP test supports 'qemu' or 'virtualbox' backends.\n\
             Use 'neodev dhcp --backend qemu' or 'neodev dhcp --backend virtualbox'"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // CLI dispatch: one flag per argument
fn cmd_clean(
    cfg: &config::Config, disc: &discovery::Discovery,
    all: bool, kernel: bool, bootloader: bool, userbin: bool, nxl: bool, nem: bool, images: bool,
) -> Result<()> {
    let opts = clean::CleanOptions { all, kernel, bootloader, userbin, nxl, nem, images };
    clean::clean(cfg, disc, &opts)
}

fn cmd_config(cfg: &config::Config) -> Result<()> {
    println!("{} NeoDev Configuration", "[*]".bold().cyan());
    println!("  NeoDOS root:       {}", cfg.neodos_root.display());
    println!("  Kernel target:     {}", cfg.kernel_target);
    println!("  Bootloader target: {}", cfg.bootloader_target);
    println!("  ESP size:          {} MB", cfg.esp_size_mb);
    println!("  NeoDOS FS size:    {} MB", cfg.neodos_size_mb);
    println!("  VM backend:        {}", cfg.vm_backend);
    println!("  VM memory:         {} MB", cfg.vm_memory_mb);
    println!("  VM CPUs:           {}", cfg.vm_cpus);
    println!("  VM network:        {}", cfg.vm_network);
    println!("  VM resolution:     {}", cfg.vm_resolution);
    println!("  OVMF code:         {}", cfg.ovmf_code.display());
    println!("  OVMF vars:         {}", cfg.ovmf_vars_template.display());
    println!("  VBox headless:     {}", cfg.vbox_headless);
    println!("  VBox VRDE:         {}", if cfg.vbox_vrde {
        format!("on ({}:{})", cfg.vbox_vrde_address, cfg.vbox_vrde_port)
    } else {
        "off".to_string()
    });
    if cfg.vbox_vrde_certificate.is_some() || cfg.vbox_vrde_private_key.is_some() {
        let show = |p: &Option<std::path::PathBuf>| {
            p.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "unset".into())
        };
        println!(
            "  VBox VRDE TLS:     {} / {}",
            show(&cfg.vbox_vrde_certificate),
            show(&cfg.vbox_vrde_private_key)
        );
    }

    report::print_discovery_report(cfg)?;
    Ok(())
}

fn cmd_nxe_meta(path: &Path, blob: Option<&Path>, inject: Option<&Path>, arch: &str) -> Result<()> {
    let manifest_path = nxe_meta::resolve_manifest_path(path);
    let parsed = nxe_meta::parse_manifest(&manifest_path, arch)?;
    let md = &parsed.metadata;

    println!("{} NXE metadata for {}", "[*]".bold().cyan(), manifest_path.display());
    println!("  Product:       {}", md.product_name);
    println!("  Product ver:   {}", md.product_version);
    println!("  File ver:      {}", md.file_version);
    if let Some(v) = &md.description { println!("  Description:   {}", v); }
    if let Some(v) = &md.author { println!("  Author:        {}", v); }
    if let Some(v) = &md.license { println!("  License:       {}", v); }
    if let Some(v) = &md.arch { println!("  Arch:          {}", v); }
    println!("  Subsystem:     {}", match md.subsystem {
        nxe_meta::SUBSYSTEM_NATIVE => "native",
        nxe_meta::SUBSYSTEM_CONSOLE => "console",
        nxe_meta::SUBSYSTEM_GUI => "gui",
        other => return Err(anyhow::anyhow!("invalid subsystem value {other}")),
    });
    if let Some(v) = &md.language { println!("  Language:      {}", v); }
    if let Some(v) = &md.min_kernel { println!("  Min kernel:    {}", v); }
    if let Some(v) = &md.dependencies { println!("  Dependencies:  {}", v); }
    if let Some(v) = &md.resource_dir { println!("  Resource dir:  {}", v); }
    if let Some(icon) = &md.icon { println!("  Icon:           {} bytes", icon.len()); }
    if let Some(v) = md.manifest_flags { println!("  Flags:         {:#x}", v); }
    if let Some(v) = &md.original_filename { println!("  Original file: {}", v); }
    println!("  Note size:     {} bytes", md.note_blob().len());

    if !parsed.enabled {
        println!("  {} generation disabled by [package.metadata.nxe] enabled = false", "[!]".bold().yellow());
        if blob.is_some() || inject.is_some() {
            anyhow::bail!("metadata generation is disabled for {}", manifest_path.display());
        }
        return Ok(());
    }

    if let Some(out) = blob {
        let data = md.note_blob();
        std::fs::write(out, &data).with_context(|| format!("cannot write {}", out.display()))?;
        println!("{} Note blob written to {} ({} bytes)", "[✓]".bold().green(), out.display(), data.len());
    }

    if let Some(nxe) = inject {
        let outcome = nxe_meta::inject_note(nxe, &md.encode_desc())?;
        println!("{} Metadata {} in {}", "[✓]".bold().green(), outcome, nxe.display());
    }
    Ok(())
}

fn cmd_list(cfg: &config::Config) -> Result<()> {
    report::print_discovery_report(cfg)
}

fn cmd_nxp(cfg: &config::Config, disc: &discovery::Discovery, all: bool, name: Option<&str>) -> Result<()> {
    build::build_nxp_packages(cfg, disc, all, name)
}

fn cmd_check_deps(cfg: &config::Config) -> Result<()> {
    let kernel_src = cfg.neodos_root.join("neodos-kernel").join("src");
    let baseline_path = cfg.neodos_root.join("check-deps-baseline.txt");
    let baseline = if baseline_path.exists() { Some(baseline_path) } else { None };
    check_deps::run_check_deps(&kernel_src, baseline.as_deref())
}

fn cmd_shell(cfg: &config::Config, _disc: &discovery::Discovery, action: &ShellAction) -> Result<()> {
    let resolve_backend = |cli: &Option<String>| -> String {
        cli.clone().unwrap_or_else(|| cfg.vm_backend.clone())
    };

    let serial_path = std::path::PathBuf::from(
        std::env::var("NEODOS_SERIAL_LOG")
            .unwrap_or_else(|_| "/tmp/neodos_serial.log".into()),
    );

    match action {
        ShellAction::Send { command, no_enter, wait, backend } => {
            let actual_backend = resolve_backend(backend);
            println!("{} Sending command to NeoDOS shell", "[*]".bold().cyan());
            println!("  Backend: {}", actual_backend);
            println!("  Command: {}", command);
            println!("  Wait:    {}s", wait);

            let auto_cfg = automation::AutomationConfig {
                backend: actual_backend,
                serial_path: Some(serial_path.clone()),
                ..Default::default()
            };
            let auto = automation::create_automation(&auto_cfg)?;

            if *no_enter {
                auto.send_keys(command)?;
            } else {
                auto.send_command(command)?;
            }

            if *wait > 0 {
                let mut monitor = automation::create_serial_monitor(&serial_path);
                let found = automation::wait_for_prompt(
                    &mut monitor,
                    std::time::Duration::from_secs(*wait),
                )?;
                if found {
                    println!("  {} Shell prompt detected", "[✓]".bold().green());
                } else {
                    println!("  {} Shell prompt not detected within {}s", "[!]".bold().yellow(), wait);
                }
            }
            Ok(())
        }
        ShellAction::Script { script, wait, timeout, backend } => {
            let actual_backend = resolve_backend(backend);
            let content = std::fs::read_to_string(script)
                .map_err(|e| anyhow::anyhow!("Failed to read script '{}': {}", script.display(), e))?;

            let commands: Vec<&str> = content.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect();

            if commands.is_empty() {
                anyhow::bail!("Script '{}' contains no commands", script.display());
            }

            println!("{} Executing script: {}", "[*]".bold().cyan(), script.display());
            println!("  Backend: {}", actual_backend);
            println!("  Commands: {}", commands.len());
            println!("  Wait:    {}s between commands", wait);
            println!("  Timeout: {}s per command", timeout);

            let auto_cfg = automation::AutomationConfig {
                backend: actual_backend,
                serial_path: Some(serial_path.clone()),
                ..Default::default()
            };
            let auto = automation::create_automation(&auto_cfg)?;
            let mut monitor = automation::create_serial_monitor(&serial_path);

            for (i, cmd) in commands.iter().enumerate() {
                println!("  [{}/{}] Sending: {}", i + 1, commands.len(), cmd);
                auto.send_command(cmd)?;

                if *wait > 0 {
                    let found = automation::wait_for_prompt(
                        &mut monitor,
                        std::time::Duration::from_secs(*wait),
                    )?;
                    if !found {
                        println!("  {} Prompt not detected after '{}'", "[!]".bold().yellow(), cmd);
                    }
                }
            }

            println!("{} Script completed", "[✓]".bold().green());
            Ok(())
        }
        ShellAction::Wait { pattern, timeout, serial } => {
            let sp = serial
                .as_ref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| serial_path.clone());
            println!("{} Waiting for pattern in serial output", "[*]".bold().cyan());
            println!("  Pattern: {:?}", pattern);
            println!("  Timeout: {}s", timeout);
            println!("  Serial:  {}", sp.display());

            let mut monitor = automation::create_serial_monitor(&sp);
            let found = monitor.wait_for(pattern, std::time::Duration::from_secs(*timeout))?;

            if found {
                println!("{} Pattern detected", "[✓]".bold().green());
            } else {
                println!("{} Pattern not detected within {}s", "[!]".bold().yellow(), timeout);
            }
            Ok(())
        }
        ShellAction::Boot { timeout, serial } => {
            let sp = serial
                .as_ref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| serial_path.clone());
            println!("{} Waiting for NeoDOS boot to complete", "[*]".bold().cyan());
            println!("  Timeout: {}s", timeout);
            println!("  Serial:  {}", sp.display());

            let mut monitor = automation::create_serial_monitor(&sp);
            let found = monitor.wait_for_boot_complete(std::time::Duration::from_secs(*timeout))?;

            if found {
                println!("{} NeoDOS boot detected", "[✓]".bold().green());
            } else {
                println!("{} Boot not detected within {}s", "[!]".bold().yellow(), timeout);
            }
            Ok(())
        }
    }
}

fn cmd_vm(cfg: &config::Config, action: &VmAction) -> Result<()> {
    let resolve = |cli: &Option<String>| -> String {
        cli.clone().unwrap_or_else(|| cfg.vm_backend.clone())
    };

    match action {
        VmAction::Start { backend, headless, net } => {
            let actual_backend = resolve(backend);
            let b = vmm::create_backend(&actual_backend)?;
            b.check_prerequisites(cfg)?;
            let net = net.as_deref().map(parse_net_mode).transpose()?;
            let vmcfg = vmm::vmcfg_from_config_net(cfg, net.map(net_mode_config_value));
            let vmcfg = vmm::VmConfig {
                headless: effective_headless(*headless, cfg, &actual_backend),
                ..vmcfg
            };
            let _ = b.stop(cfg, &vmcfg);
            std::thread::sleep(std::time::Duration::from_millis(500));
            b.ensure_vm(cfg, &vmcfg)?;
            println!("{} Starting VM (backend: {})", "[*]".bold().cyan(), actual_backend);
            b.run(cfg, &vmcfg)
        }
        VmAction::Stop { backend } => {
            let actual_backend = resolve(backend);
            let b = vmm::create_backend(&actual_backend)?;
            let vmcfg = vmm::vmcfg_from_config(cfg);
            println!("{} Stopping VM (backend: {})", "[*]".bold().cyan(), actual_backend);
            b.stop(cfg, &vmcfg)
        }
        VmAction::Reset { backend } => {
            let actual_backend = resolve(backend);
            let b = vmm::create_backend(&actual_backend)?;
            let vmcfg = vmm::vmcfg_from_config(cfg);
            println!("{} Resetting VM (backend: {})", "[*]".bold().cyan(), actual_backend);
            b.reset(cfg, &vmcfg)
        }
        VmAction::Status { backend } => {
            let actual_backend = resolve(backend);
            let b = vmm::create_backend(&actual_backend)?;
            let vmcfg = vmm::vmcfg_from_config(cfg);
            let status = b.status(cfg, &vmcfg)?;
            println!("{} VM Status (backend: {})", "[*]".bold().cyan(), actual_backend);
            vmm::print_vm_status(&status);
            println!("  Name: {}", vmcfg.name);
            Ok(())
        }
        VmAction::Create { backend, net } => {
            let actual_backend = resolve(backend);
            let b = vmm::create_backend(&actual_backend)?;
            b.check_prerequisites(cfg)?;
            let net = net.as_deref().map(parse_net_mode).transpose()?;
            let vmcfg = vmm::vmcfg_from_config_net(cfg, net.map(net_mode_config_value));
            println!("{} Creating VM (backend: {})", "[*]".bold().cyan(), actual_backend);
            b.ensure_vm(cfg, &vmcfg)
        }
        VmAction::Delete { backend } => {
            let actual_backend = resolve(backend);
            let b = vmm::create_backend(&actual_backend)?;
            let vmcfg = vmm::vmcfg_from_config(cfg);
            println!("{} Deleting VM (backend: {})", "[*]".bold().cyan(), actual_backend);
            b.delete_vm(cfg, &vmcfg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_vbox_headless(headless: bool) -> config::Config {
        let mut cfg = config::Config::default(Path::new("/tmp/neodos"));
        cfg.vbox_headless = headless;
        cfg
    }

    #[test]
    fn net_mode_accepts_config_spellings() {
        assert_eq!(parse_net_mode("user").unwrap(), run::NetMode::User);
        assert_eq!(parse_net_mode("nat").unwrap(), run::NetMode::User);
        assert_eq!(parse_net_mode("bridge").unwrap(), run::NetMode::Bridge);
        assert_eq!(parse_net_mode("bridged").unwrap(), run::NetMode::Bridge);
        assert_eq!(parse_net_mode("none").unwrap(), run::NetMode::None);
        assert_eq!(parse_net_mode("DISABLED").unwrap(), run::NetMode::None);
        assert!(parse_net_mode("bogus").is_err());
    }

    #[test]
    fn vm_commands_normalize_all_net_spellings() {
        assert_eq!(net_mode_config_value(run::NetMode::User), "user");
        assert_eq!(net_mode_config_value(run::NetMode::Tap), "bridged");
        assert_eq!(net_mode_config_value(run::NetMode::Bridge), "bridged");
        assert_eq!(net_mode_config_value(run::NetMode::None), "none");
    }

    #[test]
    fn build_step_and_item_recorders_capture_errors_and_false_flags() {
        let mut failures = Vec::new();
        record_build_step(Ok(true), "kernel", &mut failures);
        record_build_step(Ok(false), "bootloader", &mut failures);
        record_build_step(Err(anyhow::anyhow!("copy failed")), "kernel", &mut failures);
        record_build_items(Ok(vec![("ok".into(), true), ("bad".into(), false)]), "userbin", &mut failures);
        assert_eq!(failures.len(), 3);
        assert_eq!(failures[0], "bootloader");
        assert_eq!(failures[1], "kernel (copy failed)");
        assert_eq!(failures[2], "userbin:bad");
        assert!(bail_if_failures(Vec::new()).is_ok());
        let err = bail_if_failures(failures).unwrap_err().to_string();
        assert!(err.starts_with("BUILD FAILED:"));
    }

    #[test]
    fn image_sizes_default_to_config_and_derive_blocks() {
        let cfg = config::Config::default(Path::new("/tmp/neodos"));
        assert_eq!(resolve_image_sizes(&cfg, None, None, None), (100, 100, 25600));
        assert_eq!(resolve_image_sizes(&cfg, Some(64), Some(200), None), (64, 200, 51200));
        assert_eq!(resolve_image_sizes(&cfg, None, None, Some(1000)), (100, 100, 1000));
    }

    #[test]
    fn explicit_headless_flag_wins_over_config() {
        let cfg = cfg_with_vbox_headless(true);
        assert!(!effective_headless(Some(false), &cfg, "virtualbox"));
        assert!(effective_headless(Some(true), &cfg, "qemu"));
    }

    #[test]
    fn config_headless_only_applies_to_virtualbox() {
        let cfg = cfg_with_vbox_headless(true);
        assert!(effective_headless(None, &cfg, "virtualbox"));
        assert!(!effective_headless(None, &cfg, "qemu"));
    }
}
