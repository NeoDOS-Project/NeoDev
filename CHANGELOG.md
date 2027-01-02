# Changelog

## v0.14.0 (2027-01-02)

### Added

- Per-app NLT source layout: `compile_nlt_files` now discovers
  `userbin/<app>/locale/<lang>.toml` and `tools/<app>/locale/<lang>.toml` and
  compiles them to `target/nlt/<lang>/<app>.nlt` (build output tree instead of
  source directories). Per-app sources take precedence over legacy
  `data/locale/<lang>/<app>.toml` files when both exist.
- `build_nxp_packages` adds every language compiled into `target/nlt/<lang>/`
  for an app (not just hardcoded `en-US`/`es-ES`/`ca-ES`) under
  `resources/locale/<lang>/<app>.nlt`.

### Changed

- Legacy `data/locale/<lang>/<app>.toml` sources are still supported for
  compatibility: they compile to `target/nlt/<lang>/<app>.nlt` and also mirror
  `data/locale/<lang>/<app>.nlt` next to the TOML for older `embed_catalogs!`
  macros. `pack_locale_catalogs` (`collect_files`) reads `target/nlt` first
  and falls back per language to `data/locale`.
- `build_nxp_packages` now propagates `compile_nlt_files` errors (`?`) instead
  of discarding them with `let _ =`, and fails if `nltc` exits 0 without
  producing the output `.nlt` file.
- Removed `neolocale` from the legacy `tools_nxe` image binary list (it is a
  host-only tool in `tools/neolocale`, not a Ring 3 `.NXE`).

## v0.13.2 (2027-01-02)

### Fixed

- `neodev clean --nem` and `neodev clean --all` now remove all leftover
  `nem_drivers_<PID>` directories under `std::env::temp_dir()` instead of only
  the directory matching the `clean` process's own PID, which left previous
  builds behind in `/tmp` forever (NeoDev #90). Only real directories named
  `nem_drivers_<digits>` are removed (never files, symlinks or look-alike
  names), and removal errors fail `neodev clean` instead of being discarded.

## v0.13.1 (2027-01-02)

### Fixed

- `neodev build` (default/`--all`, `--quick` and selective modes) now exits
  non-zero when kernel, bootloader, user binaries, NXL libraries or NEM drivers
  fail to compile, and never generates `--image` after a failed build (NeoDev #45).
- `build_kernel`, `build_bootloader`, `build_user_bins` and `build_nxl_libs` now
  report failure when `cargo` exits 0 but the expected output binary is missing,
  and no longer print green success summaries when some items failed.
- Selective builds no longer discard errors from `compile_nlt_files` or turn
  `Result` errors into silent `false` flags that still exit 0; `neodev image`
  without `--no-build` propagates NLT/kernel/bootloader build failures and
  verifies `kernel.elf` and `bootloader.efi` exist before packaging.

## v0.13.0 (2027-01-02)

### Added

- **Native NEM v3 compiler and packer:** `neodev build --nem` compiles drivers
  directly with `rustc` and packs them into `.nem` inside NeoDev (`nem.rs`,
  `nem_elf.rs`, `nem_pack.rs`), replacing `build_nem.py` and `nem-pack.py`.
  NEM drivers are discovered from `drivers/*/Cargo.toml` with a
  `[package.metadata.nem]` table; `rustup target add` runs in each driver's
  directory so per-driver `rust-toolchain.toml` files are honored.

### Changed

- Image packaging (`collect_files`) packs every discovered NEM driver (BOOT,
  SYSTEM and DEMAND categories) instead of a hardcoded list of nine names,
  preferring fresh per-run output over `data/nem_bin` fallbacks.

### Fixed

- Unit tests no longer require the cross-compilation target
  `x86_64-unknown-none` to be installed on the host running `cargo test`
  (`nem` test uses `x86_64-unknown-linux-gnu`), and the mock `VBoxManage`
  tests retry transient `ETXTBSY` (`ExecutableFileBusy`) errors caused by
  parallel test process forks.
- `rustc` warnings for NEM drivers are no longer swallowed (previously hidden
  by `capture_output=True` in `build_nem.py`); `rustc` stderr/stdout are inherited.
- Driver failures now fail `neodev build --nem` and `neodev build` (`--all`)
  (exit code 1) and abort image builds instead of silently falling back to stale `data/nem_bin` binaries or
  leaving a stale `.nem` behind after a failed rebuild.

## v0.12.0 (2026-12-30)

### Added

- **App resources in NXP packages and image:** `userbin/<app>/resources/**`
  is added to the signed NXP archive and copied beside the image binary under
  `/NeoDOS/System/[Tools/]<app>/resources/`. Large data assets (>1 MiB, such as
  shareware IWADs) are kept image-only to avoid bloating app installs.

## v0.11.0 (2026-12-30)

### Added

- **PSF system font packaging:** `collect_files()` packs every
  `data/fonts/*.psf` into `/NeoDOS/System/Fonts/` so the kernel Font Manager
  can load fonts configured by `FontManager\FontPath`/`DefaultFont`.
- **`font_manager` dependency rule:** `check-deps` knows the kernel
  `font_manager` integration layer (Registry/VFS loading of `\Font\` objects).
- **NXE icon metadata (`NEM_ICON`):** `[package.metadata.nxe] icon = "..."`
  embeds a 48x48 ICO blob as TLV tag `0x0012` inside `.note.neodos`, so the
  icon travels with the NXE and is available to the desktop/launcher.

## v0.10.0 (2026-12-29)

### Added

- **NXP dependency and NXL artifact support:** `neopkg.toml` `deps` arrays are
  passed to `nxpbuild --dep`; package projects may point at a root-built NXL
  via `artifact`/`file` (used by the versioned `packages/nxl-*` packages).

- **A/B kernel slots in the image:** copy a stripped `kernel.elf` into the ESP.
  The builder strips DWARF from the image copy (~49 MB -> 5.5 MB; target keeps
  symbols), preallocates both 16 MiB slots (`kernel.elf`, `kernelb.elf`), and
  writes the initial 64-byte `slot.cfg` (`ACTIVE=A`, `TRIES=3`).

## v0.9.0 (2026-12-29)

### Added

- **Signed NXP packaging in the build (`neodev build --image`).**
  `build_nxp_packages` now uses `tools/nxpbuild`/`libneopkg`, packages userbin
  projects with a `neopkg.toml` (including their `resources/locale/*` NLT
  catalogs), signs with `NEODOS_PACKAGE_KEY`/`NEODOS_PACKAGE_KEY_FILE` when
  set, and generates `data/packages/index.nxi`. Generated `.nxp`/`.nxi` files
  are shipped in `C:\Temp\Packages` by the image builder.

## v0.8.0 (2026-12-27)

### Added

- **Guest display resolution control (`[vm] resolution`, `--resolution`).**
  `neodev run` and `neodev test` accept `WIDTHxHEIGHT` (for example
  `1024x768`, `1280x800`, `1920x1080`), `none`/`no-gop` (disable the graphics
  device to test serial fallback), or `default`. QEMU uses a VGA device with
  EDID advertising the requested preferred mode; VirtualBox sets
  `VBoxInternal2/EfiGraphicsResolution`. The same policy applies to
  `neodev vm start|create` through `[vm] resolution`, and `neodev config`
  prints the active value.

## v0.7.2 (2026-12-06)

### Fixed

- **Rebuild `gen-hiv` before generating the registry hives.** The image builder
  skipped the build when the binary existed, so a stale `gen-hiv` silently
  regenerated `SOFTWARE.HIV` without recent keys (e.g. the NXE signature
  policy). Cargo is incremental, so the rebuild is cheap and deterministic.

## v0.7.1 (2026-12-06)

### Changed

- **Drop the removed `ps2kbd` NEM driver from the image lists (NeoDOS #393).**
  IRQ1 decodes PS/2 scancodes directly in NeoKBD, so the driver no longer
  exists. The image already skipped it; the boot/system discovery lists now
  match, removing the spurious build failure.

## v0.7.0 (2026-12-06)

### Added

- **Automatic NXE metadata (#86).** `neodev build` now embeds a
  `.note.neodos` ELF note in every user binary, generated from its
  `Cargo.toml`: product name, version, file version, description, authors,
  license, target architecture, subsystem and sorted dependency list, with
  `[package.metadata.nxe]` overrides for subsystem, language, minimum kernel,
  resource directory, original filename and manifest flags. Missing
  `package.name`/`package.version`, invalid versions and unknown override keys
  fail the build with a path-qualified error.

  Injection appends the note as a `PT_NOTE` segment plus a non-allocated
  `SHT_NOTE` section, leaving every `PT_LOAD` segment and load address intact;
  the kernel loader is unaffected. Output is deterministic (ascending tags, no
  timestamp) and idempotent: an identical note is left untouched, a same-size
  note is rewritten in place, and a differently sized note is rejected so an
  NXE never carries two competing notes.

- **`neodev nxe-meta <crate>`** prints the generated metadata, writes the raw
  note blob (`--blob`) or injects it into an existing `.nxe` (`--inject`).

### Changed

- `build_user_bins` takes the resolved configuration so the generated note
  records the configured target architecture.


## v0.6.4 (2026-12-06)

### Fixed

- **NE2 image builder rejects names over 48 bytes (NeoDOS #759).** The fixed
  128-byte `DirEntryV2` stores at most `NAME_MAX` name bytes, but the builder
  truncated the stored name while the B-tree key kept the full path component,
  producing entries that `lookup`/`remove` could not resolve. `make_direntry`
  now fails the build with the offending name instead of truncating, and image
  entries carry the CRC32 of their content so `checksum` matches kernel writes.

## v0.6.3 (2026-12-05)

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

## v0.6.2 (2026-12-05)

### Changed

- **1-vCPU QEMU/TCG determinism (NeoDOS #917).** The stall was a kernel
  network-lock deadlock (`TCP`/`SOCKET_MANAGER` held with IF=0 while the timer
  descheduled the holder), fixed in NeoDOS `6237f17`. TCG therefore keeps
  `Skylake-Client` at every CPU count so SMEP/SMAP/NX stay exercised; KVM keeps
  `-cpu host` and `NEODOS_QEMU_CPU` still overrides the selection. A `qemu64`
  fallback was tried and discarded because it did not fix the deadlock and
  stopped testing the hardening features.

## v0.6.1 (2026-12-05)

### Added

- **Image builder: package `powercfg.nxe` (#62).** The power-plan command ships
  in `C:\NeoDOS\System\Tools`.

## v0.6.0 (2026-12-04)

### Added

- **Image builder: pack NXP packages from `data/packages` (#68).** `*.nxp`
  files are copied to `C:\Temp\Packages`, and `neoget` ships in the userland
  binaries.

- **`NEODOS_QEMU_CPU` overrides the emulated CPU model (#70).** It selects
  `-cpu host` under KVM and `Skylake-Client` under TCG by default, so
  emulator-specific failures can be isolated without editing the source.

### Fixed

- **QEMU exposes SMEP/SMAP with an explicit CPU model (#69).** The default
  `qemu64` advertises neither feature, so the kernel's NEODOS-09 hardening was
  never exercised. KVM now passes the host CPU and TCG uses `Skylake-Client`.

## v0.5.0 (2026-12-04)

### Added

- **Embedded locale catalogs (#67).** `[project] pack_locale_catalogs` (default
  `true`) lets NXEs that embed their catalogs with `libneodos::embed_catalogs!`
  skip base catalog packing; installed language packs still go to
  `Globalization`. NLT sources are compiled before user binaries when
  `--userbin` is selected, so `include_bytes!` sees fresh catalogs.

## v0.4.0 (2026-12-03)

### Added

- **`i18n.nxl` keeps its design name when packaged.** `libi18n-nxl` builds the
  NXL, but the image now ships it as `i18n.nxl`, matching
  `library_path("i18n")` and the ABI documentation (NeoDOS #882).

- **Generate and pack `SOFTWARE.hiv` and `USER.hiv` (#63/#64).** `gen-hiv`
  produces both hives next to `SYSTEM.hiv` so the registry and per-SID
  preferences start with their mounted roots; `clean` removes the generated
  files.

### Changed

- **Fresh test disk per iteration.** `neodev test` rebuilds the test hive and
  the NE2/ESP/GPT images from the build artifacts (including fresh NEM
  drivers) before each run, so a mutated or panic-dirty `disk_image.img` no
  longer contaminates the next run. `--keep-disk` keeps the old behaviour.

### Fixed

- **Deterministic NE2 image layout.** Directory nodes are sorted by depth and
  path and file extents by name, so the same inputs produce the same LBAs.
  Hash-map iteration order used to change the layout on every build, which
  turned layout-dependent filesystem bugs into unreproducible failures.

- **Serial result parsing keeps lines and locales intact.** The test runner
  now buffers partial lines, advances by raw bytes, understands the cmdtest/
  shtest markers in en-US, es-ES and ca-ES, keeps results captured before an
  early VM exit and only reports `OVERALL: PASSED` when command and shell
  suites also passed. A failing `ALGUNAS_PRUEBAS_FALLARON` used to be hidden
  behind the shell prompt.

- **Stop the test as soon as a panic appears (#65).** The runner kept polling
  until the full timeout after a kernel panic/GPF, wasting minutes and hiding
  the failure behind a long duration.

- **Abort when serial output stalls (#66).** Meaningful serial lines (excluding
  the `netpump` heartbeat) are counted and the run aborts after
  `NEODEV_STALL_SECS` (default 120, minimum 30) without progress.

## v0.3.3 (2026-11-25)

### Added

- **Image builder: package `who.nxe` and `logoff.nxe` (#65).** Both live in
  `C:\NeoDOS\System` (on the shell PATH) and are kept out of `System/Tools` to
  avoid the image-layout bug tracked in NeoDOS #792.

- **Image builder: package `net.nxe` (#60).** The NT-style account command
  ships in `C:\NeoDOS\System\Tools` so `NET USER` works after logging on as an
  administrator (NeoDOS #792 follow-up).

### Changed

- **`check-deps`: track the current kernel module tree (#56–#59).** The moved
  validation modules are tracked, the sanctioned cross-layer edges (executive,
  keyboard hardware) are declared, the inline `crate::` dependency paths are
  detected and the obsolete rules for modules moved under `syscall/` are gone.

## v0.3.2 (2026-11-25)

### Added

- **Image builder: package `neologon.nxe` in the system directory (#40).** It
  lives in `C:\NeoDOS\System` (on the shell PATH), not in `System/Tools`.

## v0.3.1 (2026-11-24)

### Added

- **Image builder: multi-leaf directory B-trees (#396).** Directories are now
  emitted as proper B-trees: entries are split into leaf-sized chunks (by
  serialized bytes) and, when more than one leaf is needed, a single internal
  node (type 0) points at them. LBAs are assigned in two passes (directory nodes
  then file data extents) and subdirectory roots / data extents are patched into
  their `DirEntry` before serialization. This removes the previous
  `bail!` on directory leaf overflow. Helpers `leaf_chunks_of` /
  `build_dir_nodes`; unit tests cover single-leaf and multi-leaf.

- **Image builder: emit the NE2 free list (#26).** The image declares
  `freelist_lba` and writes a type-3 node with the free regions instead of
  leaving the kernel to guess.

- **Image builder: chained free-list nodes (#28).** The NE2 free-list emitter now
  writes a *chain* of type-3 nodes (`next_lba`) when the region list needs more
  than the 340 regions that fit in one node, reserving the extra nodes from the
  front of the free space, instead of failing. Single-node images are byte-for-
  byte unchanged (`freelist_lba = 1`, one region). Unit tests cover single-node,
  chained and no-room cases (`plan_freelist`).

- **Image builder: package `snapshot.nxe` (#569).** The NeoFS v2 snapshot
  command is installed in `System/Tools`.

- **Image builder: data-driven NXL packaging (#586).** Every `*.nxl` built at
  the project root is packaged into `/System/Libraries`, keeping the legacy
  destination names (`fs`/`math`/`console`/`net`) and using the filename
  otherwise. Adding an NXL no longer requires editing the tool.

- **Image builder: emit the `\NeoDOS` tree (#398).** The image uses the layout
  documented in the kernel's `docs/architecture/disk-layout.md`, including
  `/Program Files`, `/ProgramData` and `/Users`.

- **Image builder: CA trust bundle (#47/#50).** The host's PEM store is
  converted to a versioned `roots.der` (`NDTB` header with cert count) at
  `/NeoDOS/System/config/roots.der`; `NEODOS_TRUST_BUNDLE` overrides the source.

- **Image builder: package the remaining system tools (#3/#23/#32/#41/#43/#44/#51).**
  `nslookup`, `netd`, `neocfg`, `netcli`, `netsrv`, `tcptest`, `neocurl`,
  `httptest` and `certctl` ship in `System/Tools`; `uptime` and `keyread` join
  the collection.

- **Locale-tagged keyboard layouts (#42).** `keyb.nxe` is gone and the image
  ships `en-US.kbd` / `es-ES.kbd` under `System/Keyboard`.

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

- **`--enable-tests` for `image` and `build --image` (#8).** The flag enables
  the boot-time test suite for a generated image.

### Changed

- **VirtualBox VRDE/headless configuration (#47 follow-up).** `[virtualbox]`
  accepts `headless`, `vrde`, `vrde_port`, `vrde_address`, `vrde_certificate`
  and `vrde_private_key`; TLS material is applied as
  `Security/ServerCertificate` / `Security/ServerPrivateKey` and an unpaired
  cert/key is rejected.

- **`neodev check-deps` baseline (#11/#12/#15/#16/#19/#24).** A baseline with
  fail-on-new violations is checked in, inline `crate::` edges are detected, the
  HAL boundary and `arch`/`idt` exception are enforced and the subsystem matrix
  follows the kernel tree.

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

### Fixed

- **`shell send` types shifted keys correctly (#52).** QEMU keys joined with
  `-` are a chord, so batching a whole line left `shift` held after a shifted
  key and the rest arrived wrong (`dir C:\\Users` typed `dir C:|Users`).
  `send_keys` now emits one `sendkey` per character through a testable
  `key_commands` helper.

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

- **Rebuild NEM drivers before packaging (#21/#22).** `build --image` rebuilds
  the drivers instead of packaging a stale `data/nem_bin` copy.

- **VirtualBox VDI freshness uses a stamp (#35).** The decision no longer
  depends on the VDI mtime, which conversion updates.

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
