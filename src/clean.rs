use crate::config::Config;
use crate::discovery::Discovery;
use anyhow::{Context, Result};
use colored::*;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub struct CleanOptions {
    pub all: bool,
    pub kernel: bool,
    pub bootloader: bool,
    pub userbin: bool,
    pub nxl: bool,
    pub nem: bool,
    pub images: bool,
}

impl CleanOptions {
    fn should_clean(&self, flag: bool) -> bool { self.all || flag }
}

pub fn clean(cfg: &Config, disc: &Discovery, opts: &CleanOptions) -> Result<()> {
    clean_with_temp_root(cfg, disc, opts, &std::env::temp_dir())
}

fn clean_with_temp_root(
    cfg: &Config, disc: &Discovery, opts: &CleanOptions, temp_root: &Path,
) -> Result<()> {
    let start = Instant::now();
    println!("{} Cleaning NeoDOS build artifacts...", "[*]".bold().cyan());

    if opts.should_clean(opts.kernel) { clean_cargo_target(disc.kernel.as_ref().map(|p| &p.path)); }
    if opts.should_clean(opts.bootloader) { clean_cargo_target(disc.bootloader.as_ref().map(|p| &p.path)); }
    if opts.should_clean(opts.userbin) { for p in &disc.user_bins { clean_cargo_target(Some(&p.path)); } }
    if opts.should_clean(opts.nxl) { for p in &disc.nxl_libs { clean_cargo_target(Some(&p.path)); } }

    if opts.should_clean(opts.images) {
        let root = &cfg.neodos_root;
        remove_if_exists(&root.join("tmp_esp.img"));
        remove_if_exists(&root.join("disk_image.img"));
        remove_if_exists(&root.join("disk_image.vdi"));
        remove_if_exists(&root.join("data/neodos_image.img"));
        remove_if_exists(&root.join("data/neodos_image2.img"));
        remove_if_exists(&root.join("data/system.hiv"));
        remove_if_exists(&root.join("data/software.hiv"));
        remove_if_exists(&root.join("data/user.hiv"));
    }

    if opts.should_clean(opts.nem) {
        let removed = clean_nem_temp_dirs(temp_root)?;
        println!("  Removed {} NEM build director{} from {}", removed, if removed == 1 { "y" } else { "ies" }, temp_root.display());
    }

    if opts.all {
        let root = &cfg.neodos_root;
        remove_if_exists(&root.join("bootloader.efi"));
        remove_if_exists(&root.join("kernel.elf"));
        for entry in walkdir::WalkDir::new(root.join("userbin")).max_depth(1).into_iter().filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".nxe") || name.ends_with(".elf") { remove_if_exists(entry.path()); }
        }
        for entry in walkdir::WalkDir::new(root).max_depth(1).into_iter().filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".nxl") { remove_if_exists(entry.path()); }
        }
        for entry in walkdir::WalkDir::new(root).max_depth(1).into_iter().filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".log") { remove_if_exists(entry.path()); }
        }
    }

    println!("{} Clean completed in {:.1}s", "[✓]".bold().green(), start.elapsed().as_secs_f64());
    Ok(())
}

fn clean_cargo_target(path: Option<&PathBuf>) {
    if let Some(path) = path {
        let target_dir = path.join("target");
        if target_dir.exists() {
            match std::fs::remove_dir_all(&target_dir) {
                Ok(_) => println!("  Removed: {}", target_dir.display()),
                Err(e) => eprintln!("  Error removing {}: {}", target_dir.display(), e),
            }
        }
    }
}

fn remove_if_exists(path: &Path) {
    if path.is_dir() { if let Err(e) = std::fs::remove_dir_all(path) { eprintln!("  Error removing {}: {}", path.display(), e); } }
    else if path.exists() { if let Err(e) = std::fs::remove_file(path) { eprintln!("  Error removing {}: {}", path.display(), e); } }
}

/// Remove `nem_drivers_<PID>` output directories left by earlier `neodev`
/// invocations under `temp_root` (not just the current process's PID).
///
/// Conservative with foreign paths: only real directories named exactly
/// `nem_drivers_` followed by ASCII digits are removed. Regular files,
/// symlinks (never followed, so nothing outside `temp_root` is traversed)
/// and other names are left untouched. Errors are propagated, not ignored.
fn clean_nem_temp_dirs(temp_root: &Path) -> Result<usize> {
    let mut removed = 0;
    let entries = std::fs::read_dir(temp_root)
        .with_context(|| format!("Failed to read temp directory {}", temp_root.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("Failed to read entry in {}", temp_root.display()))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else { continue; };
        let Some(digits) = name.strip_prefix("nem_drivers_") else { continue; };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // `DirEntry::file_type` does not follow symlinks: skip symlinks even
        // when they point to directories.
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("Failed to remove NEM build directory {}", path.display()))?;
        println!("  Removed: {}", path.display());
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "neodev-clean-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opts_nem() -> CleanOptions {
        CleanOptions {
            all: false, kernel: false, bootloader: false,
            userbin: false, nxl: false, nem: true, images: false,
        }
    }

    #[test]
    fn removes_multiple_old_pid_directories() {
        let dir = TestDir::new("pids");
        for name in ["nem_drivers_101", "nem_drivers_202", "nem_drivers_303"] {
            let sub = dir.0.join(name).join("BOOT");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("rtc.nem"), b"dummy").unwrap();
        }
        let removed = clean_nem_temp_dirs(&dir.0).unwrap();
        assert_eq!(removed, 3);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn keeps_non_pid_names_and_regular_files() {
        let dir = TestDir::new("names");
        for name in [
            "nem_drivers_old", "nem_drivers_test", "nem_drivers_backup",
            "nem_drivers_", "nem_drivers_12a", "other_nem_drivers_123",
        ] {
            std::fs::create_dir_all(dir.0.join(name)).unwrap();
        }
        std::fs::write(dir.0.join("nem_drivers_999"), b"regular file").unwrap();

        let removed = clean_nem_temp_dirs(&dir.0).unwrap();
        assert_eq!(removed, 0);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 7);
        assert!(dir.0.join("nem_drivers_999").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_symlinks_and_never_touches_targets() {
        use std::os::unix::fs::symlink;
        let dir = TestDir::new("links");
        let outside = TestDir::new("outside");
        std::fs::write(outside.0.join("keep.txt"), b"important").unwrap();

        symlink(&outside.0, dir.0.join("nem_drivers_777")).unwrap();
        symlink(outside.0.join("missing"), dir.0.join("nem_drivers_778")).unwrap();

        let removed = clean_nem_temp_dirs(&dir.0).unwrap();
        assert_eq!(removed, 0);
        assert!(std::fs::symlink_metadata(dir.0.join("nem_drivers_777")).unwrap().is_symlink());
        assert!(std::fs::symlink_metadata(dir.0.join("nem_drivers_778")).unwrap().is_symlink());
        assert_eq!(std::fs::read(outside.0.join("keep.txt")).unwrap(), b"important");
    }

    #[test]
    fn clean_returns_error_when_temp_root_cannot_be_read() {
        let dir = TestDir::new("err");
        let not_a_dir = dir.0.join("regular-file");
        std::fs::write(&not_a_dir, b"not a directory").unwrap();

        assert!(clean_nem_temp_dirs(&not_a_dir).is_err());

        let cfg = Config::default(&dir.0);
        let disc = Discovery {
            kernel: None, bootloader: None, user_bins: vec![],
            nxl_libs: vec![], nem_drivers: vec![], tools: vec![],
        };
        let err = clean_with_temp_root(&cfg, &disc, &opts_nem(), &not_a_dir).unwrap_err();
        assert!(format!("{err:#}").contains("Failed to read temp directory"));
    }
}
