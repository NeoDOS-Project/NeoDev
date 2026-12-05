# Changelog

## Unreleased

### Added

- **`i18n.nxl` keeps its design name when packaged.** `libi18n-nxl` builds the
  NXL, but the image now ships it as `i18n.nxl`, matching
  `library_path("i18n")` and the ABI documentation (NeoDOS #882).

- **Deterministic NE2 image layout.** Directory nodes are sorted by depth and
  path and file extents by name, so the same inputs produce the same LBAs.
  Hash-map iteration order used to change the layout on every build, which
  turned layout-dependent filesystem bugs into unreproducible failures.

- **Fresh test disk per iteration.** `neodev test` rebuilds the test hive and
  the NE2/ESP/GPT images from the build artifacts (including fresh NEM
  drivers) before each run, so a mutated or panic-dirty `disk_image.img` no
  longer contaminates the next run. `--keep-disk` keeps the old behaviour.

- **Image builder: package `net.nxe`.** The NT-style account command ships in
  `C:\NeoDOS\System\Tools` so `NET USER` works after logging on as an
  administrator (NeoDOS #792 follow-up).

- **`neodev rdp` launches a local RDP client against the VM's VRDE endpoint.**
  It reuses `[virtualbox] vrde_address` / `vrde_port`, maps wildcard bind
  addresses to loopback, and selects `sdl-freerdp`, the Remmina Flatpak or
  `xfreerdp` automatically. `--print` prints the resolved command for use from a
  headless host. This command runs on the machine with the display, so it does
  not require a NeoDOS checkout or project discovery.

- **GitHub Actions CI (#38).** Pull requests and pushes to `main` now run
  `cargo test --locked`, `cargo clippy --all-targets --locked -- -D warnings` and
  `cargo build --release --locked` on stable Rust with cached artifacts. The five
  clippy warnings that would have broken the new gate are fixed as well: unused
  `UNIX_EPOCH` import, manual `div_ceil`, needless borrow, needless range loop,
  and a complex tuple type in `image.rs` factored into `FreeRegion` /
  `FreelistPlan` aliases.

- **Image builder: package `snapshot.nxe` (#569).** Add `snapshot` to the
  `System/Tools` list so the NeoFS v2 snapshot command is installed at
  `C:\System\Tools\snapshot.nxe` (NeoDOS #569).

- **Image builder: multi-leaf directory B-trees (#396).** Directories are now
  emitted as proper B-trees: entries are split into leaf-sized chunks (by
  serialized bytes) and, when more than one leaf is needed, a single internal
  node (type 0) points at them. LBAs are assigned in two passes (directory nodes
  then file data extents) and subdirectory roots / data extents are patched into
  their `DirEntry` before serialization. This removes the previous
  `bail!` on directory leaf overflow. Helpers `leaf_chunks_of` /
  `build_dir_nodes`; unit tests cover single-leaf and multi-leaf.

### Added

- **Image builder: package `neologon.nxe`, `who.nxe`, `logoff.nxe` (#40/#65).**
  All three live in `C:\NeoDOS\System` (on the shell PATH). Keeping them out
  of `System/Tools` also avoids the image-layout bug tracked in NeoDOS #792.

### Fixed

- **Headless QEMU tests no longer keep `-d int,cpu_reset` on.** The trace
  writes one record per hardware interrupt (well over 100 MB per run) and its
  host I/O perturbs TCG timing, which contributed to the 1-vCPU TCPTEST stalls.
  `NEODOS_QEMU_TEST_DEBUG=1` restores the trace for debugging; interactive
  `neodev run` keeps it.

- **Stalled test iterations are not retried by default.** `neodev test
  --stall-retries <N>` (default 0) can rerun an iteration that stops producing
  serial output, killing the VM and rebuilding the disk first. With the default
  a stall fails the run, so a real deadlock is not hidden; deterministic
  command/shell/kernel failures are never retried.

- **1-vCPU QEMU/TCG determinism (NeoDOS #917).** The stall was a kernel
  network-lock deadlock (`TCP`/`SOCKET_MANAGER` held with IF=0 while the timer
  descheduled the holder), fixed in NeoDOS `6237f17`. TCG therefore keeps
  `Skylake-Client` at every CPU count so SMEP/SMAP/NX stay exercised; KVM keeps
  `-cpu host` and `NEODOS_QEMU_CPU` still overrides the selection. A `qemu64`
  fallback was tried and discarded because it did not fix the deadlock and
  stopped testing the hardening features.

- **Serial result parsing keeps lines and locales intact.** The test runner
  now buffers partial lines, advances by raw bytes, understands the cmdtest/
  shtest markers in en-US, es-ES and ca-ES, keeps results captured before an
  early VM exit and only reports `OVERALL: PASSED` when command and shell
  suites also passed. A failing `ALGUNAS_PRUEBAS_FALLARON` used to be hidden
  behind the shell prompt.

- **`shell send` types shifted keys correctly (#52).** QEMU keys joined with
  `-` are a chord, so batching a whole line left `shift` held after a shifted
  key and the rest arrived wrong (`dir C:\\Users` typed `dir C:|Users`).
  `send_keys` now emits one `sendkey` per character through a testable
  `key_commands` helper.

- **CLI image-size overrides are applied.** `neodev image --esp-size`,
  `--neodos-size` and `--blocks` (and the matching `build --image` flags) were
  parsed but ignored: the command always used the configuration values and a
  default block count. They now override the project defaults, and `--blocks`
  is derived from `--neodos-size` (256 blocks per MB) when omitted.

- **`vm start` / `vm create --net` honors every network spelling.** `nat`,
  `user`, `tap`, `bridge`, `bridged`, `none` and `disabled` are normalized the
  same way as `neodev run`; unknown values are rejected instead of silently
  falling back to `[vm] network`. The VirtualBox network change now checks
  `VBoxManage`'s exit status instead of ignoring failures.

- **Actionable bridged-network error.** When `vboxnetflt` is not loaded,
  VirtualBox fails later with `VERR_SUPDRV_COMPONENT_NOT_FOUND`. NeoDev now
  detects it before reconfiguring the VM and prints the `modprobe` command and
  the `modules-load.d` snippet needed to persist it.

- **Configuration errors are no longer swallowed.** A malformed global,
  project or explicit `--config` file reports its path and TOML error, and a
  missing `--config` file is an error. An invalid `[vm] network` value is
  rejected at load time. The default network is now `user` (as documented) and
  the default NeoDOS partition size is `100` MB, matching the CLI and docs.

- **ESP/image helper failures are no longer ignored.** `dd`, `mkfs.fat`, `mmd`
  and `mcopy` used `status()?`, which only reports spawn errors: a non-zero exit
  still produced a "successful" but empty or corrupt ESP image. Their exit
  status and stderr are now checked. A failure to build NEM drivers is also
  reported instead of being discarded with `let _ =`, so a stale `data/nem_bin`
  fallback is visible.

- **The ESP grows to fit `neodos.fs`.** When `esp_size_mb` was equal to (or
  smaller than) the NE2 filesystem, copying the filesystem into the ESP failed
  with `Disk full` after formatting. The ESP now grows by the payload size plus
  FAT headroom and prints the new size.

- **The DHCP integration test parses localized result markers.** The guest
  prints `dhcptest` results in the active locale, but `neodev dhcp` only looked
  for the English `DHCPTEST_COMPLETE` / `DHCPTEST_PASSED` strings, so a passing
  Spanish or Catalan run ended in a timeout. The completion, pass and failure
  markers are now recognized for `en-US`, `es-ES` and `ca-ES`. The test also
  restores `data/system.hiv` on every exit path, including image-build and
  VM-start failures, so an aborted run cannot leave the test hive in place.

- **Image builder: chained free-list nodes (#28).** The NE2 free-list emitter now
  writes a *chain* of type-3 nodes (`next_lba`) when the region list needs more
  than the 340 regions that fit in one node, reserving the extra nodes from the
  front of the free space, instead of failing. Single-node images are byte-for-
  byte unchanged (`freelist_lba = 1`, one region). Unit tests cover single-node,
  chained and no-room cases (`plan_freelist`).

- **Image builder: warn on driverless images, support multi-region free list
  (#25).** `build_ne2_image()` now prints a loud warning when it is about to
  package an image with zero NEM drivers (`data/nem_bin`/build output empty),
  which previously produced a "successful" image whose boot-time driver tests
  (`ob_set_datetime_rtc_write_acks`) failed for non-obvious reasons. The NE2
  free-list node is now emitted from a computed region list (up to 340 regions
  per node) and fails fast if more than one node would be required instead of
  silently truncating.

- **`ntpd.nxe` is now installed into `/System/Tools`.** The NTP/SNTP daemon
  (`NeoDOS-Project/NeoDOS#26`) is a Ring 3 service at
  `C:\System\Tools\ntpd.nxe`. It was missing from `collect_files()`, so the
  `Ntpd` service failed to start with `NotFound`.
- **`netapplier.nxe` is now installed into `/System/Tools`.** The network
  configuration applier service (`NeoDOS-Project/NeoDOS#365`) is a new Ring 3
  service at `C:\System\Tools\netapplier.nxe`. `collect_files()` has a hardcoded
  user-binary list, so without this entry the built binary was silently omitted
  from the NE2 image and the `NetApplier` service could not start.

## v0.3.0 (2026-09-27)

### Fixed

- **VirtualBox stale VDI (issue #1)**: `neodev test --backend virtualbox`
  never refreshed `disk_image.vdi`, so it could boot the previous kernel even
  after `neodev build --quick --image` produced a newer `disk_image.img`.
  - New single authoritative path `vbox::ensure_vdi_current()` owns the
    `raw image -> VDI` freshness policy and is now called by both
    `ensure_vm()` (`run`) and `start_headless()` (`test`, `dhcp`).
  - Deterministic rule: regenerate when the VDI is missing or when
    `mtime(img) > mtime(vdi)`; equal timestamps mean current (no sleep/fudge
    factor).
  - The medium is detached before replacement and re-attached afterwards, so an
    attached VDI is never blindly deleted or overwritten. VM name, firmware,
    chipset, AHCI controller, port/device, MAC and network config are preserved.
  - A running/paused VM is never modified; regeneration fails with a clear
    error instead. Missing `disk_image.img` and `VBoxManage convertfromraw`
    failures return actionable errors (source, destination, exit status,
    output) instead of silently booting a stale VDI.
  - Post-conversion verification: the VDI must exist and be at least as new as
    the raw image.
  - Regression tests cover missing VDI, newer/equal/stale VDI, missing IMG,
    conversion failure and paths containing spaces.

### Changed

- Removed every compiler and Clippy warning across the crate: simplified
  iterator/`map_or`/sort patterns, used `div_ceil`, removed dead struct fields
  and unused parameters, and moved the test module to the end of its file.
- Bumped to `0.3.0`.

### Added

- `scripts/` tooling for VirtualBox validation (reused from local harnesses):
  `vbox-vdi-sync-check.sh` and `vbox-boot-probe.py`.

## v0.2.1 (2026-09-26)

### Fixed

- **NE2 directory leaf overflow**: `make_btree_leaf()` could declare more entries
  than it serialized when a directory exceeded a single leaf, producing a
  structurally inconsistent leaf and silently dropping entries.
  - `/Programs` (34 entries) overflowed the ~28-entry capacity: `reboot`,
    `shtest`, `stresscmd`, `tree`, `ver`, `vol` were lost, and `ping`/`ps`
    lookups failed.
  - `make_btree_leaf()` now fails fast with a diagnostic (directory, requested
    count, capacity) instead of truncating.
  - Rebalanced `programs_nxe`/`tools_nxe` so every generated leaf fits
    (all programs remain present; `System/Tools` is on the shell PATH).
  - Added regression tests: leaf at capacity succeeds; over-capacity fails
    explicitly; declared count always equals serialized count.
- **Explicit-flag build used a 10 MB image**: `build --kernel/--userbin/...`
  passed a hardcoded `2560` NE2 blocks instead of the configured
  `--neodos-blocks` (default 25600 = 100 MB).  This produced a too-small image
  that could panic the kernel at boot.  Now it uses `neodos_blocks`, matching
  the `--all` and `--quick` paths.
- **QEMU ignored the configured CPU count**: `run` and `start_headless` never
  passed `-smp`, so `neodev run`/`neodev test` always booted a single vCPU
  regardless of `[vm] cpus`.  This forced `netd` onto the BSP and starved
  userland.  Both paths now honor `vmcfg.cpus`.

## v0.2.0 (2025-07-17)

### Major

- **Standalone repository**: NeoDev extracted from NeoDOS to `github.com/NeoDOS-Project/NeoDev`
- **Configurable NeoDOS path**: `--neodos-path` CLI flag, `NEODOS_PATH` env var, or auto-detect
- **Multi-source configuration**: layered loading from `~/.config/neodev/neodev.toml`, project `neodev.toml`, and explicit `--config`
- **CLI aliases**: `build` → `b`, `image` → `i`, `run` → `r`, `test` → `t`, `clean` → `c`, `config` → `cfg`, `list` → `ls`

### Changed

- All hardcoded NeoDOS paths replaced with configurable fields
- `project_root` renamed to `neodos_root` across the codebase
- Configuration loading completely rewritten for multi-source merge
- Improved error messages for missing NeoDOS project root

### Removed

- Internal dependency on NeoDOS directory structure
- Hardcoded references to `tools/neodev/` path within NeoDOS
- Legacy `find_project_root()` replaced with `resolve_neodos_root()`

## v0.1.0 (2025-04-01)

- Initial release (inside NeoDOS repository)
- Build, image, run, test, clean, and VM management commands
- QEMU and VirtualBox backends
- NE2 filesystem and GPT image generation
