# WISP OS v1.5.2

Horizons 1–3 plus the v1.5.1 and v1.5.2 polishing passes, targeting x86_64
UEFI. (The v1.2.0 release-engineering notes follow below.)

## Changes in v1.5.2 (over v1.5.1)

A second whole-tree polishing pass: every logic chain traced top to bottom
(language core, shell/persistence, boot, packaging), the runnable test
suites re-run, and a dependency/version audit. No new features, no format
changes. Highlights (full account in `CHANGES.md`):

- The shell's `save` usage error printed a literal `\n` instead of ending
  its line (a double-escaped newline in `cmd_save`); fixed.
- `input()` no longer clones its prompt string, and `fmt()` appends string
  arguments straight from the caller's buffer instead of copying each one
  twice -- fewer allocations on the hot string paths.
- `import()` now folds case before stripping a `.wisp` suffix, so
  `import("MATH.Wisp")` resolves like `import("math")` (previously only
  exact-lowercase and all-uppercase suffixes were recognised).
- `disks` renders a placeholder instead of panicking if an unidentified
  disk ever reaches the listing (defensive parity with `format`).
- `run.sh` gained `UEFI_OVMF_CODE=<path>` to select the firmware image
  explicitly; `tests/iso_test.py`'s argv-inspection tests now run on hosts
  without OVMF installed (they stub QEMU and only needed a stand-in file
  for the pre-flight check).
- Documentation drift fixed: `USB_INSTALL.md` and the manual's
  version-at-a-glance row still named 1.5.0/1.5.1 artifacts; all release
  references now track `Cargo.toml` (1.5.2).
- The RustSec advisory database was checked against all 16 registry
  crates in `Cargo.lock`: no advisories match. The Python test/tooling
  surface is standard-library only (NumPy is needed solely by
  `tools/train_tiny_nn.py`, as documented).

## Changes in v1.5.1 (over v1.5.0)

A hardening and polish pass over the whole tree; no new features, no format
changes. Highlights (full account in `CHANGES.md`): `rand()` no longer
overflows on ranges wider than 2^63; `pcall` catchability is a raise-site
property, so a user `error()` with a sentinel-looking message is catchable;
stale-copy reclamation never frees slots linked from a winner's chain and no
longer re-validates every chained winner on every operation; a corrupt
winner can no longer block deleting its key, and a generation-field
corruption can no longer permanently brick one; partition detection takes
precedence over stale raw-store magic; Tab completion no longer duplicates
mid-word text and matches program names case-insensitively; the shell no
longer sweeps the save store before every prompt; the PS/2 Pause sequence no
longer injects stray keystrokes; scrollback tracking can no longer
desynchronize from the screen on very large framebuffer modes. Documentation
(`WISP_LANGUAGE.md`, `SAVE_FORMAT.md`, `MANUAL.md`, module docs) was
reconciled with the code.

## Changes (v1.5.0)

- **Horizon 1 — voice & door.** 16550 COM1 serial console with a 32 KiB
  diagnostic log ring (`dmesg`); UEFI Runtime Services preserved across
  `exit_boot_services` with `reboot`/`poweroff`/`halt`; wall-clock time from a
  pre-exit RTC snapshot with CMOS fallback, monotonic tick progression, an
  optional `sys.tz` offset and a `date` command; shell comfort (Tab
  completion, paged `cat`, `help <cmd>`, `lspci`, 200-row scrollback,
  first-line app descriptions in `ls`, `sys.autorun`); keyboard layout tables
  for `us`, `uk`, `de`, `fr`, `es`, `dvorak` and `colemak` across PS/2 and USB
  HID with Shift/AltGr/Caps Lock (`keymap`, persisted in `sys.keymap`); and a
  PC-speaker `beep(hz, ms)` builtin via PIT channel 2 with Esc interruption.
- **Horizon 2 — language.** Wisp 1.4: soft builtin dispatch so user `fn`/`let`
  bindings shadow post-1.1 builtins; bitwise builtins (`band`, `bor`, `bxor`,
  `bnot`, `shl`, `shr`, `lshr`, `rgb_parts`); formatting (`pad_left`,
  `pad_right`, `hex`, `bin`, `int`, `fixed`, `fmt`); integer helpers
  (`divmod`, `pow`, `isqrt`, `muldiv`, variadic `min`/`max`, `sum`);
  `pcall`/`error` with uncatchable Esc and OOM paths; richer diagnostics
  (token columns, source lines with carets, call-stack traces, module
  attribution); modules via `import(name)` with `LIB/*.wisp` in the boot
  snapshot and cycle detection; a standard library in `esp/LIB/`; compound
  assignments and `enumerate`/`last`; an updated EBNF grammar and a Horizon 2
  host conformance suite.
- **Horizon 3 — autonomy.** Save format v3 with multi-slot chained values up
  to 64 KiB, backward-compatible with v2 and exhaustively crash-tested; a 64
  KiB multi-slot program store with `rm`/`cp`/`mv`/`cat`/`export` shell
  commands; Wisp Studio v3 with F4 search and F7 go-to-line; and sandboxed
  `file.read_file`/`write_file`/`append_file`/`list_files`/`delete_file`
  builtins over `file.<name>` records on the save disk.

A post-1.5.0 local-LLM inference prototype was reviewed and **dropped**: it
contradicted the documented roadmap (LLM-scale inference remains a non-goal in
`docs/MANUAL.md`), never compiled, and carried unresolved spec gaps. No `llm`
code path exists in the tree. See the resolution record in `TODO.md`.

## Verification

`./build.sh` (release, `x86_64-unknown-uefi`, `--locked`) passes with zero
warnings and the host suite passes 350 tests with 0 failures. The v1.5.1
polishing pass additionally re-ran the Python test suites (26 tests), the
QEMU acceptance run (all 47 framebuffer checks), and the release packaging
(`make_release.sh --iso`, checksums verified). The v1.2.0 QEMU suites (acceptance,
fault, AHCI, IDE, NVMe, USB, installer) are unchanged by these features and
remain the regression baseline; see the v1.2.0 notes below for their evidence.

The v1.5.2 pass ran in a sandbox without a Rust toolchain, QEMU or xorriso:
it re-ran the Python host-tooling suites (26 tests, 2 skipped without
xorriso), linted the Python tools with `ruff`, parsed every Rust source
with a tree-sitter grammar, `bash -n`-checked every shell script, and
checked `Cargo.lock`'s 16 registry crates against the RustSec advisory
database (no matches). The cargo build, the 350-test host suite and the
QEMU suites must be re-run on a toolchain host before v1.5.2 artifacts are
cut -- they are the release gate, not this pass.

## Distribution

Assets follow the same naming as v1.2.0 with the new version
(`wisp-os-v1.5.2-*`), produced by `scripts/make_release.sh [--iso]` with
SHA-256 manifests and `BUILD_INFO.json` provenance.

---

# WISP OS v1.2.0

Release engineering sprint, 2026-11-03. Target: x86_64 UEFI.

## Changes

- Integrates Wisp Studio editing, syntax checks, execution and persisted programs,
  native NVMe and USB mass storage, and explicit save-disk selection. Existing
  work in these components was preserved, audited and regression-tested.
- Protects save media against changed superblocks and corrupt generation headers.
  Corrupt keys can be explicitly replaced without reclaiming their valid older
  copies before the replacement commits. ATA geometry and request addresses are
  checked before issuing DMA commands.
- Removes a kernel panic from invalid indexed-call assignments, fixes indexed
  expression statements and REPL comments, and bounds constructed syntax depth,
  token allocation and accumulated interactive source. Errors leave a usable prompt.
- Validates framebuffer mappings before drawing, prevents extreme-coordinate
  wraparound, and tracks both PS/2 Shift keys independently.
- Refuses partition/mapper targets in the Linux USB installer, preserves test
  output directories, replaces OCR dependencies with exact bitmap decoding, and
  pins locked builds to nightly-2026-10-21.
- Adds deterministic live ISOs, minimal runtime packages and build provenance.
  Packaging uses a common source snapshot, stages complete results before replacing
  local artifacts, and includes SHA-256 manifests.

The architectural boundaries remain: firmware access ends before kernel handoff;
editor state and language logic are tested independently from framebuffer/input;
storage transports share the sector interface and persistence format. No network
stack was added.

## Measured resource improvement

The same optimized allocation-tracking tests measured malformed save-value decoding:

| Payload | Before | After |
| --- | ---: | ---: |
| 5-byte invalid list | 68,096 allocated bytes | 4,096 allocated bytes |
| 571-byte nested invalid value | 262,704 allocated bytes | 12,848 allocated bytes |

These are cumulative allocation measurements for malformed input, not throughput
benchmarks. No runtime speedup is claimed.

## Verification

Detailed commands, results and independent review evidence are recorded in
[SPRINT_VERIFICATION.md](https://github.com/recursive-ai-dev/wisp-os/blob/v1.2.0/docs/SPRINT_VERIFICATION.md)
and [TODO.md](https://github.com/recursive-ai-dev/wisp-os/blob/v1.2.0/TODO.md).
The production binary uses optimized LTO with all fault-test features disabled.
The final host suite passed 323 tests, Python tooling passed 26 tests, and 94
distinct host tests passed AddressSanitizer checks. All applicable QEMU suites
and an extracted-runtime startup check passed.
The lockfile's 16 registry package versions were checked against the OSV advisory
API on 2026-11-03; the response reported no matching advisories. This does not
constitute a proof that dependencies contain no vulnerabilities.

## Distribution

- `wisp-os-v1.2.0-BOOTX64.EFI`: standalone executable; install as `EFI/BOOT/BOOTX64.EFI`.
- `wisp-os-v1.2.0-runtime.zip`: EFI, bundled apps, user documentation and USB installers.
- `wisp-os-v1.2.0-live.iso`: UEFI live environment and installer.
- `wisp-os-v1.2.0.tar.gz` and `.zip`: source plus prebuilt EFI for development/rebuilding.
- `wisp-os-v1.2.0-BUILD_INFO.json` and `SHA256SUMS`: source/compiler identity and checksums.

Verify downloaded assets with `sha256sum -c SHA256SUMS`. The archives contain
additional per-file checksums. Builds and packages are reproducible with the same
source, toolchain and `SOURCE_DATE_EPOCH` in the recorded environment.

## Limitations

Validation is on Linux x86_64 with QEMU/OVMF; physical hardware, macOS and Windows
installer execution were not tested in this sprint. Only x86_64 UEFI is supported;
there are no ARM or legacy BIOS binaries. EFI is unsigned, so Secure Boot requires
a separately trusted signature or suitable firmware configuration.

Strict Clippy retains 46 kernel and 10 host-library diagnostics reproduced from
the original workspace; no new diagnostics were introduced. LeakSanitizer could
not scan threads under the host ptrace policy; AddressSanitizer ran with leak
detection disabled and without changing host security settings.

Native 4KiB-sector save media remains read-only because the 512-byte commit format
cannot guarantee atomic writes there. Controller/device coverage remains the
existing bounded implementation; QEMU coverage is not a guarantee for every real
USB/NVMe controller. Studio's 16KiB edit buffer still exceeds the 4,042-byte source
capacity of one persisted program slot. See USB_INSTALL.md and README.md for the
supported media and boot paths.
