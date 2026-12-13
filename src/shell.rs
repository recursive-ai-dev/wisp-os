//! The interactive command shell: prompt, line editing, and command
//! dispatch. The command set lives in [`SHELL_COMMANDS`] (with `help`
//! entries and dispatch arms), so that table is the authoritative list.
//!
//! Runs entirely on our own drivers (`keyboard.rs` for input, `clock.rs` for
//! timing) -- there is no Boot Services left to lean on by the time this
//! runs; see `main.rs`'s boot sequence and `fs::snapshot_apps` for how
//! `APPS/*.wisp` made it into memory before Boot Services went away.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::storage;
use crate::allocator;
use crate::lapic;
use crate::paging;
use crate::pmm;
use crate::gfx::{self, Console};
use crate::keyboard;
use crate::line_editor::{self, History};
use crate::usb_hid;
use crate::clock;
use crate::save_format;
use crate::wisp;
use crate::wisp::value::Value;

/// Target address for `__fault_test_pagefault`: canonical (bits 63:48 all
/// equal to bit 47, so this takes `#PF`, not `#GP`) but 16 TiB up --
/// nowhere near this kernel's actual physical memory map, which
/// `paging.rs`'s own boot-time debugcon line confirms tops out at a few
/// GiB. See that command's match arm for the full reasoning.
#[cfg(feature = "fault-test-hooks")]
const FAULT_TEST_UNMAPPED_ADDR: u64 = 0x0000_1000_0000_0000;

/// A tight, `#[unsafe(naked)]` downward-walking loop that repeatedly
/// subtracts a full page from a *scratch* pointer (RAX) and touches the new
/// bottom byte through it, used by `__fault_test_guard_overflow` to
/// deliberately walk off the bottom of the mainline stack into its guard
/// page -- while leaving the real RSP completely untouched.
///
/// Deliberately raw asm, not a Rust function calling itself recursively:
/// at this project's actual release profile (`opt-level = "s"`,
/// `lto = true`), naive "recursion with no base case" is exactly the shape
/// LLVM's tail-call/loop-conversion optimizations target -- it could
/// silently turn a recursive version of this test into a non-growing
/// infinite loop that never actually faults, producing a false pass (or a
/// hang) instead of a real proof. A hand-written loop is deterministic and
/// immune to that class of optimization entirely, matching this project's
/// established preference for raw asm over relying on Rust codegen
/// wherever correctness is safety-critical (see `idt.rs`'s RCX-vs-RDI
/// postmortem).
///
/// # Why a scratch pointer, not RSP itself
/// An earlier version of this walked RSP itself downward (`sub rsp, 4096`
/// in a loop). That produced a *cascading* `#8` Double Fault instead of a
/// clean `#14` Page Fault: by the time the probing write actually touched
/// the guard page, RSP itself already pointed inside it, so the CPU's own
/// exception-delivery frame push -- which happens at the *current* RSP --
/// also faulted, escalating to `#DF` per the CPU's documented
/// contributory-exception rules (Intel SDM Vol 3, 6.15). That's real,
/// correct CPU behavior (and exactly the scenario [`fault_test_stack_overflow`]
/// exists to test on purpose, in isolation), but it defeats the point of
/// *this* test: proving the guard mapping itself is genuinely absent,
/// isolated from what happens to RSP separately. Probing through RAX
/// instead keeps RSP valid throughout, so the resulting fault is a clean,
/// single `#PF` with `cr2` reporting exactly the probed address -- the
/// guard-page equivalent of `__fault_test_pagefault`'s direct write.
///
/// Never returns by design -- it either faults (the intended outcome, at
/// which point `idt.rs`'s fault handler takes over and halts) or, if the
/// guard page is somehow broken, keeps walking downward into whatever
/// memory follows it; `tests/fault_test.py`'s own external timeout is what
/// bounds that failure mode, not anything in this function.
///
/// # Safety
/// Must only ever be invoked from `__fault_test_guard_overflow`'s hidden
/// shell command.
#[cfg(feature = "fault-test-hooks")]
#[unsafe(naked)]
unsafe extern "C" fn fault_test_guard_overflow() -> ! {
    core::arch::naked_asm!(
        "mov rax, rsp",
        "2:",
        "sub rax, 4096",
        "mov byte ptr [rax], 0",
        "jmp 2b",
    )
}

/// A tight, `#[unsafe(naked)]` downward-walking loop -- identical in shape
/// to [`fault_test_guard_overflow`], but walking the *real* RSP instead of
/// a scratch pointer -- used by `__fault_test_stack_overflow` to simulate
/// an actual runaway stack overflow (e.g. unbounded recursion) rather than
/// a synthetic probe of the guard mapping alone.
///
/// This is the exact disaster scenario `gdt.rs`'s module doc comment
/// describes as the reason `DOUBLE_FAULT_STACK`/IST1 exist at all: RSP
/// itself walks into the guard page, so the CPU's own attempt to deliver
/// the resulting `#PF` -- which pushes its exception frame at the
/// now-invalid RSP -- also faults, escalating to `#8` Double Fault (Intel
/// SDM Vol 3, 6.15's contributory-exception rules). Without IST1 forcing a
/// stack switch for vector 8, that `#DF`'s own frame push would fail for
/// the exact same reason and silently triple-fault the whole machine into
/// a hard reset, with zero diagnostic output -- until this test, that path
/// had never actually been exercised end to end, only assumed correct from
/// the architecture. `tests/fault_test.py` asserts the resulting `#DF` is
/// caught and reported rather than the machine going silent.
///
/// # Safety
/// Must only ever be invoked from `__fault_test_stack_overflow`'s hidden
/// shell command -- it permanently destroys the mainline stack by design,
/// which is fine: the fault handler this deliberately triggers never
/// returns either way.
#[cfg(feature = "fault-test-hooks")]
#[unsafe(naked)]
unsafe extern "C" fn fault_test_stack_overflow() -> ! {
    core::arch::naked_asm!(
        "2:",
        "sub rsp, 4096",
        "mov byte ptr [rsp], 0",
        "jmp 2b",
    )
}

/// A constant the W^X write-protect test tries to overwrite. Being a plain
/// immutable `static` with no interior mutability, rustc places it in the
/// image's read-only `.rdata` section, which `paging.rs` maps read-only;
/// with `CR0.WP` set even ring 0 must fault on the write.
#[cfg(feature = "fault-test-hooks")]
static WP_PROBE: u64 = 0x5752_4954_4550_524F;

/// A writable buffer pre-filled with `ret` (0xC3) that the W^X
/// execute-disable test calls into. Being `static mut`, it lives in the
/// image's writable `.data` section, which `paging.rs` maps non-executable:
/// the call must fault on the instruction fetch. If NX were not enforced,
/// the `ret` would simply return and the test command would report that
/// instead of faulting -- a clean, observable failure, never a hang.
#[cfg(feature = "fault-test-hooks")]
static mut NX_PROBE: [u8; 16] = [0xC3; 16];

const PROMPT: &str = "> ";

/// The startup banner.
///
/// Deliberately no longer names specific hardware. It used to read "own
/// GDT/IDT/PIC/PIT", which was exactly true when it was written and
/// became a lie the moment this kernel started bringing up the APIC:
/// on a machine with usable ACPI tables the 8259 is fully masked and
/// the PIT's line is masked at the I/O APIC, so a banner claiming them
/// describes hardware that is sitting there doing nothing. And it
/// cannot simply be updated to name the APIC instead, because the
/// legacy path is still a real, supported fallback -- which controller
/// is live genuinely varies per boot, and is reported honestly by the
/// `ACPI:`/`APIC:`/`USB:` lines `main.rs` prints just above this banner,
/// where it can be specific about what actually happened.
///
/// "Custom Kernel" stays in the text: `tests/acceptance_test.py`'s
/// `wait_for_boot` uses that substring as its discriminator against
/// OVMF's own built-in EDK II shell banner, and has since this project
/// left Boot Services (see CHANGES.md).
///
/// The version comes from `Cargo.toml` at compile time, so the banner,
/// `version`, and the release archive's name can never disagree.
const BANNER: &str = concat!(
    "===========================================================\n",
    " WISP OS v", env!("CARGO_PKG_VERSION"), " -- Minimal Custom Kernel Shell\n",
    " hand-built from firmware up; no network stack, by design\n",
    "===========================================================\n",
    "Type 'help' for a list of commands. Esc stops a running program.\n",
    "\n",
);


pub struct Shell {
    /// Every `APPS/*.wisp` file, read into memory by `fs::snapshot_apps`
    /// while Boot Services was still alive. `run <name>` and `ls`/`ls APPS`
    /// both serve from this instead of live filesystem access, which no
    /// longer exists once Boot Services is gone -- see `CHANGES.md` for
    /// why a real post-exit block-device driver is out of scope for this
    /// phase.
    apps: alloc::vec::Vec<(String, String)>,
    /// State for the xorshift64 PRNG backing WISP's `rand()` builtin.
    /// Seeded once at startup from the CPU cycle counter (see
    /// `Shell::new`); never re-seeded, so successive `run` invocations of
    /// different scripts don't repeat the same sequence.
    rng_state: u64,
    /// The selected save disk. A present disk may still
    /// be unmounted (blank or foreign) until `format` provisions it.
    /// Owned here, not dropped after boot, specifically so `save`/`load`
    /// (this module's own commands below, and the WISP builtins that will
    /// route through them in a later Build Order step) can issue commands
    /// at any later point in the shell's lifetime.
    save_disk: Option<save_format::SaveDisk>,
    save_disk_index: Option<usize>,
    other_disks: Vec<(usize, save_format::SaveDisk)>,
    /// Lines typed at the `>` prompt, for Up/Down.
    history: History,
    /// Lines typed at the `wisp>` prompt, kept separately (they are WISP,
    /// not shell commands) and across sessions.
    wisp_history: History,
}

impl Shell {
    pub fn new(apps: alloc::vec::Vec<(String, String)>, disks: Vec<save_format::SaveDisk>, selected: Option<usize>) -> Self {
        let mut save_disk = None;
        let mut other_disks = Vec::new();
        for (index, disk) in disks.into_iter().enumerate() {
            if Some(index) == selected { save_disk = Some(disk); }
            else { other_disks.push((index, disk)); }
        }
        Self {
            apps,
            rng_state: seed_rng(),
            save_disk,
            save_disk_index: selected,
            other_disks,
            history: History::new(),
            wisp_history: History::new(),
        }
    }

    /// Draw the startup banner and hand control to the shell loop. Never
    /// returns: idles the CPU between keystrokes via `keyboard::wait_for_key`
    /// (which itself halts the CPU between interrupts) and only exits the
    /// machine through a panic, an unhandled CPU exception, or a firmware
    /// shutdown -- there is no "return to firmware" path once Boot Services
    /// is gone.
    pub fn run(&mut self, console: &mut Console) -> ! {
        self.load_saved_keymap();
        console.write_str(BANNER);
        // Boot-complete marker for the test harnesses: emitted exactly once,
        // after the banner is on screen and immediately before the first
        // prompt starts accepting keystrokes. `tests/*.py` wait for this
        // line in the debugcon log instead of sleeping a fixed time and
        // hoping boot finished -- a fixed sleep was observed to lose
        // keystrokes when the host was busy running several VMs at once.
        crate::debugcon::write_str("[shell] ready\n");

        self.run_autorun_if_configured(console);

        loop {
            self.print_prompt(console);
            // The completion candidate list is built lazily, inside the
            // completer, so an Enter that never presses Tab never sweeps
            // the save-slot headers off the disk.
            let line = read_shell_prompt_line(console, &mut self.history, &mut || {
                completable_program_names(&self.apps, self.save_disk.as_ref())
            });
            console.newline();
            self.execute(line.trim(), console);
        }
    }

    fn load_saved_keymap(&self) {
        let Some(disk) = self.save_disk.as_ref().filter(|d| d.is_mounted()) else {
            return;
        };
        if let Ok(Some(Value::Str(name))) = disk.load("sys.keymap") {
            if let Some(id) = crate::keymap::LayoutId::from_name(&name) {
                crate::keymap::set_active(id);
            }
        }
    }

    fn run_autorun_if_configured(&mut self, console: &mut Console) {
        let autorun_name = self
            .save_disk
            .as_ref()
            .filter(|d| d.is_mounted())
            .and_then(|d| d.load("sys.autorun").ok().flatten())
            .and_then(|v| match v {
                Value::Str(s) => {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| String::from(trimmed))
                }
                _ => None,
            });
        if let Some(name) = autorun_name {
            let _ = writeln!(console, "Autorun (sys.autorun): {name}");
            self.cmd_run(console, &name);
        }
    }

    fn print_prompt(&self, console: &mut Console) {
        console.set_fg(gfx::ACCENT);
        console.write_str(PROMPT);
        console.set_fg(gfx::FOREGROUND);
    }

    fn execute(&mut self, line: &str, console: &mut Console) {
        if line.is_empty() {
            return;
        }

        let (cmd, rest) = match line.split_once(' ') {
            Some((c, r)) => (c, r),
            None => (line, ""),
        };

        match cmd {
            "help" => self.cmd_help(rest, console),
            "clear" => console.clear(),
            "echo" => self.cmd_echo(rest, console),
            "ls" => self.cmd_ls(rest, console),
            "cat" => self.cmd_cat(rest, console),
            "rm" => self.cmd_rm(rest, console),
            "cp" => self.cmd_cp(rest, console),
            "mv" => self.cmd_mv(rest, console),
            "export" => self.cmd_export(rest, console),
            "run" => self.cmd_run(console, rest),
            "ide" | "edit" => {
                if let Err(message) = crate::ide::run(console, &self.apps, &mut self.rng_state, self.save_disk.as_ref(), rest) {
                    console.set_fg(gfx::ERROR);
                    let _ = writeln!(console, "ide: {message}");
                    console.set_fg(gfx::FOREGROUND);
                }
            }
            "wisp" => self.cmd_wisp(console),
            "uptime" => self.cmd_uptime(console),
            "date" => self.cmd_date(console),
            "dmesg" => self.cmd_dmesg(console),
            "lspci" => self.cmd_lspci(console),
            "keymap" => self.cmd_keymap(rest, console),
            "version" => self.cmd_version(console),
            "mem" => self.cmd_mem(console),
            "save" => self.cmd_save(rest, console),
            "load" => self.cmd_load(rest, console),
            "keys" => self.cmd_keys(console),
            "delete" => self.cmd_delete(rest, console),
            "format" => self.cmd_format(console),
            "disks" => self.cmd_disks(console),
            "disk" => self.cmd_disk(rest, console),
            "reboot" => self.cmd_reboot(console),
            "poweroff" => self.cmd_poweroff(console),
            "halt" => self.cmd_halt(console),
            // Hidden, feature-gated, never listed in `cmd_help`: exists
            // purely so `tests/fault_test.py` can prove the GDT/IDT/
            // fault-screen path built in this phase actually catches and
            // reports a real CPU exception instead of silently resetting
            // the VM. Off in the normal release binary -- see Cargo.toml.
            #[cfg(feature = "fault-test-hooks")]
            "__fault_test_int3" => {
                console.write_str("triggering a deliberate int3 breakpoint exception...\n");
                // SAFETY: `int3` is the dedicated one-byte breakpoint
                // opcode (0xCC); it's always permitted regardless of the
                // IDT gate's DPL (unlike the general `int n` form, whose
                // gate-DPL-vs-CPL check this bypasses), and vector 3 has a
                // real gate in `idt.rs` pointing at `fault_handler_entry`,
                // which reports the exception (to both the debug port and
                // the framebuffer) and halts -- it never returns, so
                // nothing after this can run, by design.
                unsafe { core::arch::asm!("int3", options(nomem, nostack)) };
            }
            // Proves `paging.rs`'s own page tables actually fault on a
            // genuinely unmapped address, not just "whatever firmware
            // happened to leave unmapped" -- `tests/fault_test.py` asserts
            // both the vector (#14 Page Fault) and `cr2` (the faulting
            // address) against this exact target.
            #[cfg(feature = "fault-test-hooks")]
            "__fault_test_pagefault" => {
                console.write_str("triggering a deliberate page fault (write to an unmapped address)...\n");
                // SAFETY: none -- this is a deliberate fault, by design.
                // `FAULT_TEST_UNMAPPED_ADDR` is canonical (so this reliably
                // takes `#PF`, not `#GP` from a non-canonical address) but
                // far outside anything `paging::init` ever maps -- this
                // kernel's entire physical memory map tops out at a few
                // GiB (see `paging.rs`'s own boot-time "pages_mapped~="
                // debugcon line), and this target is 16 TiB up, nowhere
                // near any real or reserved region a real memory map could
                // plausibly report. A plain volatile write (not raw asm)
                // is fine here, unlike the guard-overflow test below: there
                // is no loop or recursion for the optimizer to collapse,
                // and a volatile write is never elided.
                unsafe {
                    core::ptr::write_volatile(FAULT_TEST_UNMAPPED_ADDR as *mut u8, 0x42);
                }
            }
            // Proves the *mainline* stack's guard page (Build Order Step 4
            // of the Phase 2 plan) is genuinely unmapped, not just "there
            // happens to be a gap." `tests/fault_test.py` asserts the
            // vector (#14 Page Fault) and that `cr2` falls inside the
            // guard range `paging.rs` itself logged at boot (see
            // `paging::init`'s "[paging] guard page:" debugcon lines) --
            // ground truth from the same run, not a guessed address.
            #[cfg(feature = "fault-test-hooks")]
            "__fault_test_guard_overflow" => {
                console.write_str("triggering a deliberate mainline-stack guard-page overflow...\n");
                // SAFETY: none -- this permanently destroys the mainline
                // stack by design, which is fine: the fault handler this
                // deliberately triggers never returns either way (see
                // `idt.rs::fault_handler_entry`), so nothing ever tries to
                // unwind back through the frames this walks past.
                unsafe { fault_test_guard_overflow() };
            }
            // Proves the double-fault stack/IST1 mechanism (`gdt.rs`)
            // actually survives a *real* stack overflow -- RSP itself
            // walking into the guard page, not just a synthetic probe --
            // instead of silently triple-faulting the machine. See
            // `fault_test_stack_overflow`'s doc comment for the full
            // reasoning; `tests/fault_test.py` asserts the resulting #8
            // Double Fault is caught and reported.
            #[cfg(feature = "fault-test-hooks")]
            "__fault_test_stack_overflow" => {
                console.write_str("triggering a deliberate real stack overflow (RSP walks into the guard page)...\n");
                // SAFETY: none -- destroys the mainline stack (including
                // RSP itself) by design; this is exactly the scenario
                // IST1/DOUBLE_FAULT_STACK exist to survive.
                unsafe { fault_test_stack_overflow() };
            }
            // W^X, half one: a ring-0 write to the kernel's own read-only
            // data must fault (#14 with P=1, W=1) now that `.rdata` is
            // mapped read-only and `CR0.WP` is set. The probe's address is
            // logged first so `tests/fault_test.py` can match `cr2` against
            // it exactly.
            #[cfg(feature = "fault-test-hooks")]
            "__fault_test_wp" => {
                let target = core::ptr::addr_of!(WP_PROBE) as u64;
                let _ = crate::debugcon::write_fmt(format_args!("[fault_test] wp target=0x{target:x}\n"));
                console.write_str("triggering a deliberate write to read-only kernel data...\n");
                // SAFETY: none -- a deliberate write to a read-only page,
                // which must fault and never return.
                unsafe { core::ptr::write_volatile(target as *mut u64, 0) };
                console.set_fg(gfx::ERROR);
                console.write_str("write to read-only data did NOT fault: write protection is not enforced\n");
                console.set_fg(gfx::FOREGROUND);
                crate::debugcon::write_str("[fault_test] wp NOT enforced\n");
            }
            // W^X, half two: executing from a writable data page must fault
            // (#14 with the instruction-fetch bit set) now that every
            // non-code page carries NX.
            #[cfg(feature = "fault-test-hooks")]
            "__fault_test_nx" => {
                let target = core::ptr::addr_of!(NX_PROBE) as *const u8;
                let _ = crate::debugcon::write_fmt(format_args!("[fault_test] nx target=0x{:x}\n", target as u64));
                console.write_str("triggering a deliberate call into a non-executable data page...\n");
                // SAFETY: none -- a deliberate jump into data, which must
                // fault on the instruction fetch. Were NX not enforced, the
                // buffer holds only `ret`, so the call returns harmlessly
                // and the failure is reported below.
                unsafe {
                    let f: extern "C" fn() = core::mem::transmute::<*const u8, extern "C" fn()>(target);
                    f();
                }
                console.set_fg(gfx::ERROR);
                console.write_str("call into data did NOT fault: execute-disable is not enforced\n");
                console.set_fg(gfx::FOREGROUND);
                crate::debugcon::write_str("[fault_test] nx NOT enforced\n");
            }
            _ => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "unknown command: {cmd}\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    fn cmd_help(&self, rest: &str, console: &mut Console) {
        let topic = rest.trim();
        if !topic.is_empty() {
            let detail = match topic {
                "help" => "help [command] -- Show the command list or detailed usage for one command.",
                "clear" => "clear -- Clear the framebuffer console.",
                "echo" => "echo <text> -- Print <text> back to the screen.\n  Example: echo hello world",
                "ls" => "ls [APPS|PROGRAMS] -- List bundled APPS and saved PROGRAMS with sizes and descriptions.",
                "cat" => "cat <name> -- Print the WISP source of a saved program or bundled app.\n  Example: cat hello",
                "rm" => "rm <name> -- Delete a saved program (prog.<name>) from the save disk.",
                "cp" => "cp <src> <dst> -- Copy a saved program or bundled app to saved program prog.<dst>.",
                "mv" => "mv <src> <dst> -- Rename saved program prog.<src> to prog.<dst>.",
                "export" => "export <name> -- Emit a program's source framed with BEGIN/END markers to screen and serial.",
                "run" => "run <name> -- Run a saved program (preferred) or bundled app.\n  Example: run hello",
                "ide" | "edit" => "ide [name] (or edit [name]) -- Open Wisp Studio on <name> (default 'main').\n  Keys: F1 Help, F2 Save, F3 Open, F4 Search, F5 Run, F6 Check, F7 Line, F10/Esc Exit.",
                "wisp" => "wisp -- Start the interactive WISP REPL ('vars' lists definitions, 'exit' leaves).",
                "uptime" => "uptime -- Show elapsed time and timer ticks since boot.",
                "date" => "date -- Show current wall-clock date/time (uses sys.tz minute offset if saved).",
                "dmesg" => "dmesg -- Print the 32 KiB kernel diagnostic log ring.",
                "lspci" => "lspci -- List discovered PCI and Intel VMD devices.",
                "keymap" => "keymap [us|uk|de|fr|es|dvorak|colemak] -- Show or switch the active keyboard layout (persists in sys.keymap).",
                "mem" => "mem -- Show kernel heap and physical frame allocator statistics.",
                "version" => "version -- Show the kernel version, memory protections, and active clock.",
                "save" => "save <key> <value> -- Crash-atomically save string <value> under <key>.",
                "load" => "load <key> -- Load and print the value stored under <key>.",
                "keys" => "keys -- List all keys stored on the selected save disk.",
                "delete" => "delete <key> -- Delete <key> from the selected save disk.",
                "disks" => "disks -- List discovered AHCI, NVMe and USB storage devices.",
                "disk" => "disk <n> -- Select disk <n> for save/load operations without modifying it.",
                "format" => "format -- Provision the selected disk for WISP saves (requires typing ERASE).",
                "reboot" => "reboot -- Flush disk cache and cold-reset the machine.",
                "poweroff" => "poweroff -- Flush disk cache and request firmware shutdown.",
                "halt" => "halt -- Flush disk cache, disable interrupts, and halt the CPU.",
                _ => {
                    console.set_fg(gfx::ERROR);
                    let _ = writeln!(console, "help: unknown command '{topic}'");
                    console.set_fg(gfx::FOREGROUND);
                    return;
                }
            };
            let _ = writeln!(console, "{detail}");
            return;
        }
        console.write_str(
            "Available commands (type 'help <cmd>' for details):\n\
             \x20\x20help [cmd]    Show this list or help for one command\n\
             \x20\x20clear / echo  Clear the screen / print text back\n\
             \x20\x20ls / cat <n>  List APPS & PROGRAMS / print a program's source\n\
             \x20\x20run <name>    Run a saved program or bundled WISP app\n\
             \x20\x20ide [name]    Wisp Studio: edit, save, check and run ('edit' also works)\n\
             \x20\x20wisp          Interactive WISP prompt ('exit' to leave)\n\
             \x20\x20uptime / date Show elapsed uptime or wall-clock date and time\n\
             \x20\x20dmesg / lspci Print kernel boot log ring or PCI device inventory\n\
             \x20\x20keymap [name] Show or switch keyboard layout (us/uk/de/fr/es/dvorak/colemak)\n\
             \x20\x20mem / version Show memory usage or kernel version and protections\n\
             \x20\x20save / load   save <k> <v> or load <k> on the selected save disk\n\
             \x20\x20keys / delete List or delete keys on the save disk\n\
             \x20\x20disks / disk  List disks or select disk <n>; 'format' initializes saves\n\
             \x20\x20reboot / poweroff / halt  Restart, power off, or halt the machine\n\
             Press Esc to stop a running program. Tab completes commands and apps;\n\
             PageUp/PageDown scroll back; Arrows, Home, End, Delete and Up/Down edit.\n",
        );
    }

    fn cmd_echo(&self, rest: &str, console: &mut Console) {
        console.write_str(rest);
        console.newline();
    }

    /// `save <key> <value>`: stores everything after the key as a plain
    /// WISP string (the same "rest of the line, verbatim" shape as
    /// `echo`), the same real, hardware-backed save path a WISP script's
    /// `save()` builtin will route through in a later Build Order step --
    /// a second, WISP-independent verification surface that isolates "the
    /// driver is broken" from "the interpreter plumbing is broken."
    fn cmd_save(&mut self, rest: &str, console: &mut Console) {
        // A value is part of the documented usage; an empty one is only
        // reachable with an explicit trailing space, never by omission.
        let Some((key, value_text)) = rest.split_once(' ') else {
            console.set_fg(gfx::ERROR);
            console.write_str("save: expected 'save <key> <value>'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        if key.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("save: expected 'save <key> <value>'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }
        let Some(disk) = self.save_disk.as_ref() else {
            console.set_fg(gfx::ERROR);
            console.write_str("save: no save disk selected (use 'disks' and 'disk <n>')\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        let value = Value::Str(Rc::new(value_text.to_string()));
        match disk.save(key, &value) {
            Ok(()) => {
                let _ = write!(console, "saved '{key}'\n");
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "save: {msg}\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    /// `load <key>`: prints the value's display string (the same rendering
    /// `print()` uses), or a clear "not found"/error message.
    fn cmd_load(&mut self, rest: &str, console: &mut Console) {
        let key = rest.trim();
        if key.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("load: expected 'load <key>'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }
        let Some(disk) = self.save_disk.as_ref() else {
            console.set_fg(gfx::ERROR);
            console.write_str("load: no save disk selected (use 'disks' and 'disk <n>')\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        match disk.load(key) {
            Ok(Some(value)) => {
                let _ = write!(console, "{}\n", value.to_display_string());
            }
            Ok(None) => {
                let _ = write!(console, "load: '{key}' not found\n");
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "load: {msg}\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    /// `keys`: every key on the save disk with its stored size, then how
    /// much of the store's capacity is in use.
    fn cmd_keys(&mut self, console: &mut Console) {
        let Some(disk) = self.save_disk.as_ref() else {
            console.set_fg(gfx::ERROR);
            console.write_str("keys: no save disk selected (use 'disks' and 'disk <n>')\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        match disk.keys() {
            Ok(keys) => {
                for (key, len) in &keys {
                    let tag = if key.starts_with("sys.") {
                        " [system]"
                    } else {
                        ""
                    };
                    let _ = write!(console, "     {key}  ({len} bytes){tag}\n");
                }
                let _ = write!(console, "{} of {} keys in use\n", keys.len(), save_format::MAX_KEYS);
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "keys: {msg}\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    /// `delete <key>`: remove a key from the save disk, freeing its slot.
    fn cmd_delete(&mut self, rest: &str, console: &mut Console) {
        let key = rest.trim();
        if key.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("delete: expected 'delete <key>'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }
        let Some(disk) = self.save_disk.as_ref() else {
            console.set_fg(gfx::ERROR);
            console.write_str("delete: no save disk selected (use 'disks' and 'disk <n>')\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        match disk.delete(key) {
            Ok(true) => {
                let _ = write!(console, "deleted '{key}'\n");
            }
            Ok(false) => {
                let _ = write!(console, "delete: '{key}' not found\n");
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "delete: {msg}\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    /// `format`: provision the selected disk as a WISP save store. This is the
    /// only path that ever writes outside an existing store, so it names
    /// the exact device and the exact destructive range, and proceeds
    /// only if the user types the confirmation word in full.
    fn cmd_format(&mut self, console: &mut Console) {
        let Some(disk) = self.save_disk.as_mut() else {
            console.set_fg(gfx::ERROR);
            console.write_str("format: no save disk selected (use 'disks' and 'disk <n>')\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        let (first_sector, last_sector) = match disk.format_range() {
            Ok(range) => range,
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "format: {msg}\n");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
        };
        let (model, serial) = match disk.hba().info() {
            Some(info) => (info.model(), info.serial()),
            None => ("?", "?"),
        };
        let total = disk.total_sectors();
        // 513 sectors = 256.5 KiB; show the half so the prompt matches the
        // save-format spec's own size line instead of silently truncating.
        let region_kib_x2 = save_format::REGION_SECTORS * u64::from(storage::SECTOR_SIZE) * 2 / 1024;
        let region_size = if region_kib_x2 % 2 == 0 {
            format!("{} KiB", region_kib_x2 / 2)
        } else {
            format!("{}.5 KiB", region_kib_x2 / 2)
        };
        console.set_fg(gfx::ERROR);
        let _ = write!(
            console,
            "format: this ERASES sectors {first_sector}-{last_sector} ({region_size}) of:\n\
             \x20 {}  model '{model}'  serial '{serial}'  {} MiB\n\
             {}\
             Type ERASE to continue, anything else to cancel: ",
            disk.hba().location(),
            total * u64::from(storage::SECTOR_SIZE) / (1024 * 1024),
            if disk.is_mounted() {
                "It currently holds a WISP save store; every saved value will be lost.\n"
            } else {
                ""
            },
        );
        console.set_fg(gfx::FOREGROUND);
        let answer = read_line(console, LineMode::Program, None);
        console.newline();
        keyboard::clear_stop_request();
        if answer.trim() != "ERASE" {
            console.write_str("format: cancelled, nothing was written\n");
            return;
        }
        match disk.format() {
            Ok(()) => {
                console.write_str("format: save disk formatted (save/load available)\n");
                crate::debugcon::write_str("[save_format] disk provisioned by explicit 'format' command\n");
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "format: {msg} (save/load unavailable)\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    fn cmd_disks(&self, console: &mut Console) {
        let mut disks: Vec<(usize, &save_format::SaveDisk)> = self.other_disks.iter().map(|(i, d)| (*i, d)).collect();
        if let (Some(index), Some(disk)) = (self.save_disk_index, self.save_disk.as_ref()) { disks.push((index, disk)); }
        disks.sort_by_key(|(index, _)| *index);
        if disks.is_empty() { console.write_str("No supported AHCI, NVMe or USB disks found.\n"); }
        for (index, disk) in disks {
            // `Disk::info` is `Some` for every disk the discovery path
            // constructs (each `from_*` constructor rejects an
            // unidentified device), but this is the user-facing listing:
            // a placeholder reads better than a panic if that invariant
            // is ever relaxed, and matches `cmd_format`'s own fallback.
            let model = disk.hba().info().map_or("?", |info| info.model());
            let state = if disk.hba().is_failed() { "offline" }
                else if disk.hba().native_sector_size() != 512 { "4Kn read-only; saves need an aligned future format" }
                else if disk.is_mounted() { "WISP saves mounted" }
                else if disk.format_range().is_ok() { "not formatted for WISP" }
                else { "foreign/unsupported partitions; format refused" };
            let _ = writeln!(console, "{} {index}: {} '{}' {} MiB -- {state}",
                if Some(index) == self.save_disk_index { "*" } else { " " },
                disk.hba().location(), model, disk.total_sectors() / 2048);
        }
        console.write_str("Use 'disk <n>' to select a save disk; selection never formats it.\n");
    }

    fn cmd_disk(&mut self, rest: &str, console: &mut Console) {
        let Ok(index) = rest.trim().parse::<usize>() else {
            self.cmd_disks(console);
            return;
        };
        if Some(index) != self.save_disk_index {
            let Some(position) = self.other_disks.iter().position(|(i, _)| *i == index) else {
                console.write_str("disk: unknown disk number (use 'disks')\n");
                return;
            };
            let (_, next) = self.other_disks.remove(position);
            if let (Some(previous), Some(disk)) = (self.save_disk_index.take(), self.save_disk.take()) {
                self.other_disks.push((previous, disk));
            }
            self.save_disk = Some(next);
            self.save_disk_index = Some(index);
        }
        let _ = writeln!(console, "Selected disk {index} for saves (no disk contents changed).");
    }

    /// List boot-time apps, saved source projects, or both with their origin.
    fn cmd_ls(&self, path: &str, console: &mut Console) {
        let normalized = path.trim().trim_matches('/').to_ascii_uppercase();
        if !normalized.is_empty() && normalized != "APPS" && normalized != "PROGRAMS" {
            console.set_fg(gfx::ERROR);
            let _ = write!(
                console,
                "ls: '{path}': no live filesystem after boot (try 'ls', 'ls APPS' or 'ls PROGRAMS')\n"
            );
            console.set_fg(gfx::FOREGROUND);
            return;
        }

        let mut count = 0;
        if normalized != "PROGRAMS" {
            for (name, source) in &self.apps {
                if let Some(desc) = extract_app_description(source, 42) {
                    let _ = writeln!(console, "     {name}  ({} bytes) [bundled] -- {desc}", source.len());
                } else {
                    let _ = writeln!(console, "     {name}  ({} bytes) [bundled]", source.len());
                }
                count += 1;
            }
        }
        if normalized != "APPS" {
            match crate::projects::list(self.save_disk.as_ref()) {
                Ok(names) => {
                    for name in names {
                        let _ = writeln!(console, "     {name}.wisp  [saved prog.{name}]");
                        count += 1;
                    }
                }
                Err(message) => {
                    console.set_fg(gfx::ERROR);
                    let _ = writeln!(console, "ls: {message}");
                    console.set_fg(gfx::FOREGROUND);
                    return;
                }
            }
        }
        if count == 0 { console.write_str("(empty)\n"); }
        if normalized != "PROGRAMS" {
            let skipped = crate::fs::skipped_apps_count();
            if skipped > 0 {
                let _ = writeln!(console, "({skipped} skipped: see dmesg)");
            }
        }
    }

    fn cmd_dmesg(&self, console: &mut Console) {
        let mut last_was_newline = true;
        crate::log::with_ring(|ring| {
            let total = ring.total_written();
            let retained = ring.len() as u64;
            if total > retained {
                let _ = writeln!(
                    console,
                    "[dmesg: showing last {} of {} bytes]",
                    ring.len(),
                    total
                );
            }
            ring.visit_bytes(|chunk| {
                for &b in chunk {
                    match b {
                        b'\n' => {
                            console.newline();
                            last_was_newline = true;
                        }
                        0x20..=0x7e => {
                            let s = [b];
                            if let Ok(ch) = core::str::from_utf8(&s) {
                                console.write_str(ch);
                            }
                            last_was_newline = false;
                        }
                        _ => {}
                    }
                }
            });
        });
        if !last_was_newline {
            console.newline();
        }
    }

    fn cmd_cat(&self, rest: &str, console: &mut Console) {
        let name = rest.trim();
        if name.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("cat: expected a program name, e.g. 'cat hello'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }
        let source = match crate::projects::load_source(name, &self.apps, self.save_disk.as_ref()) {
            Ok(Some(s)) => s,
            Ok(None) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "cat: '{name}' not found in saved programs or bundled apps");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "cat: {msg}");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
        };
        let page_lines = crate::line_editor::Screen::rows(console).saturating_sub(2).max(1);
        for (idx, line) in source.lines().enumerate() {
            if idx > 0 && idx % page_lines == 0 {
                console.set_fg(gfx::ACCENT);
                console.write_str("-- more (Space/Enter: next page, q/Esc: quit) --");
                console.set_fg(gfx::FOREGROUND);
                let key = keyboard::wait_for_key();
                console.newline();
                if key == keyboard::ESC || key == b'q' || key == b'Q' {
                    keyboard::clear_stop_request();
                    break;
                }
            }
            let _ = writeln!(console, "{line}");
        }
    }

    fn cmd_rm(&mut self, rest: &str, console: &mut Console) {
        let name = rest.trim();
        if name.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("rm: expected a saved program name, e.g. 'rm demo'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }
        match crate::projects::delete_source(name, self.save_disk.as_ref()) {
            Ok(true) => {
                if let Ok(norm) = crate::projects::normalize_name(name) {
                    let _ = writeln!(console, "removed prog.{norm}");
                }
            }
            Ok(false) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "rm: saved program '{name}' not found");
                console.set_fg(gfx::FOREGROUND);
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "rm: {msg}");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    fn cmd_cp(&mut self, rest: &str, console: &mut Console) {
        let mut parts = rest.split_whitespace();
        let (Some(src), Some(dst), None) = (parts.next(), parts.next(), parts.next()) else {
            console.set_fg(gfx::ERROR);
            console.write_str("cp: expected 'cp <src> <dst>'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        match crate::projects::copy_source(src, dst, &self.apps, self.save_disk.as_ref()) {
            Ok(()) => {
                if let (Ok(s), Ok(d)) = (
                    crate::projects::normalize_name(src),
                    crate::projects::normalize_name(dst),
                ) {
                    let _ = writeln!(console, "copied '{s}' -> prog.{d}");
                }
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "cp: {msg}");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    fn cmd_mv(&mut self, rest: &str, console: &mut Console) {
        let mut parts = rest.split_whitespace();
        let (Some(src), Some(dst), None) = (parts.next(), parts.next(), parts.next()) else {
            console.set_fg(gfx::ERROR);
            console.write_str("mv: expected 'mv <src> <dst>'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        match crate::projects::move_source(src, dst, self.save_disk.as_ref()) {
            Ok(()) => {
                if let (Ok(s), Ok(d)) = (
                    crate::projects::normalize_name(src),
                    crate::projects::normalize_name(dst),
                ) {
                    if s == d {
                        // move_source treats this as a no-op; do not
                        // present it as a rename that happened.
                        let _ = writeln!(console, "prog.{s} unchanged");
                    } else {
                        let _ = writeln!(console, "renamed prog.{s} -> prog.{d}");
                    }
                }
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "mv: {msg}");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    fn cmd_export(&self, rest: &str, console: &mut Console) {
        let name = rest.trim();
        if name.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("export: expected a program name, e.g. 'export hello'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }
        let norm = match crate::projects::normalize_name(name) {
            Ok(n) => n,
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "export: {msg}");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
        };
        let source = match crate::projects::load_source(&norm, &self.apps, self.save_disk.as_ref()) {
            Ok(Some(s)) => s,
            Ok(None) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "export: '{name}' not found");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
            Err(msg) => {
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "export: {msg}");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
        };
        let begin = format!("--- BEGIN WISP EXPORT {norm}.wisp ({} bytes) ---\n", source.len());
        let end = "--- END WISP EXPORT ---\n";
        console.write_str(&begin);
        crate::debugcon::write_str(&begin);
        console.write_str(&source);
        crate::debugcon::write_str(&source);
        if !source.ends_with('\n') {
            console.newline();
            crate::debugcon::write_str("\n");
        }
        console.write_str(end);
        crate::debugcon::write_str(end);
    }

    fn cmd_lspci(&self, console: &mut Console) {
        let devices = crate::pci::cached_devices();
        if devices.is_empty() {
            console.write_str("No PCI devices found.\n");
            return;
        }
        for dev in devices {
            let desc = crate::pci::class_description(dev.class, dev.subclass, dev.prog_if);
            if let Some(domain) = crate::pci::vmd_domain(dev.address) {
                let _ = writeln!(
                    console,
                    "vmd{domain}:{:02x}:{:02x}.{:x} [{:04x}:{:04x}] {:02x}:{:02x}.{:02x} {desc}",
                    dev.address.bus,
                    dev.address.device,
                    dev.address.function,
                    dev.vendor_id,
                    dev.device_id,
                    dev.class,
                    dev.subclass,
                    dev.prog_if
                );
            } else {
                let _ = writeln!(
                    console,
                    "{:02x}:{:02x}.{:x} [{:04x}:{:04x}] {:02x}:{:02x}.{:02x} {desc}",
                    dev.address.bus,
                    dev.address.device,
                    dev.address.function,
                    dev.vendor_id,
                    dev.device_id,
                    dev.class,
                    dev.subclass,
                    dev.prog_if
                );
            }
        }
    }

    fn cmd_keymap(&mut self, rest: &str, console: &mut Console) {
        let arg = rest.trim();
        if arg.is_empty() {
            let current = crate::keymap::active();
            let _ = writeln!(console, "Active keymap: {} ({})", current.name(), current.description());
            console.write_str("Available layouts:\n");
            for layout in crate::keymap::ALL_LAYOUTS {
                let mark = if layout == current { "*" } else { " " };
                let _ = writeln!(console, " {mark} {:<8} {}", layout.name(), layout.description());
            }
            return;
        }
        let Some(layout) = crate::keymap::LayoutId::from_name(arg) else {
            console.set_fg(gfx::ERROR);
            let _ = writeln!(
                console,
                "keymap: unknown layout '{arg}' (choose us, uk, de, fr, es, dvorak, or colemak)"
            );
            console.set_fg(gfx::FOREGROUND);
            return;
        };
        crate::keymap::set_active(layout);
        let mut persisted = false;
        if let Some(disk) = self.save_disk.as_ref().filter(|d| d.is_mounted()) {
            let val = Value::Str(Rc::new(String::from(layout.name())));
            persisted = disk.save("sys.keymap", &val).is_ok();
        }
        let _ = writeln!(
            console,
            "Keymap set to '{}' ({}){}.",
            layout.name(),
            layout.description(),
            if persisted { ", saved in sys.keymap" } else { "" }
        );
    }

    fn cmd_run(&mut self, console: &mut Console, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            console.set_fg(gfx::ERROR);
            console.write_str("run: expected a program name, e.g. 'run hello'\n");
            console.set_fg(gfx::FOREGROUND);
            return;
        }

        let filename = resolve_program_filename(name);
        let saved = match crate::projects::normalize_name(name) {
            Ok(name) => match crate::projects::load_source(&name, &[], self.save_disk.as_ref()) {
                Ok(source) => source,
                Err(message) => {
                    console.set_fg(gfx::ERROR);
                    let _ = writeln!(console, "run: {message}");
                    console.set_fg(gfx::FOREGROUND);
                    return;
                }
            },
            Err(_) => None,
        };
        // Borrowed, not cloned: a second full copy of the source would
        // double its heap residency for the whole run.
        let source = match saved.as_deref().or_else(|| self.apps.iter().find(|(n, _)| n.eq_ignore_ascii_case(&filename)).map(|(_, s)| s.as_str())) {
            Some(source) => source,
            None => {
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "run: '{filename}' not found in bundled apps or saved programs\n");
                console.set_fg(gfx::FOREGROUND);
                return;
            }
        };

        let result = run_program_source_detailed(source, console, &mut self.rng_state, self.save_disk.as_ref());
        if let Err((e, details)) = result {
            // A stop is logged (just the fact and the line -- never message
            // text, which can quote what the user typed) so the test
            // harness can verify it without OCR'ing a scrolling screen.
            if e.message == wisp::interp::STOPPED_MESSAGE {
                let _ = crate::debugcon::write_fmt(format_args!(
                    "[wisp] {filename} stopped by Esc at line {}\n",
                    e.line
                ));
            }
            console.set_fg(gfx::ERROR);
            let _ = write!(console, "{}\n", e.to_detailed_string(&details));
            console.set_fg(gfx::FOREGROUND);
        }
    }

    /// `wisp`: an interactive WISP session. Each line runs as soon as it
    /// is complete -- brackets balanced, see `wisp::open_brackets` --
    /// against one `Session` that keeps every global, function and list
    /// the session has built until `exit`. See `docs/WISP_LANGUAGE.md`,
    /// "The interactive prompt".
    fn cmd_wisp(&mut self, console: &mut Console) {
        console.write_str(
            "WISP interactive prompt: each line runs as you enter it; an expression\n\
             shows its value. 'vars' lists definitions, 'exit' leaves. Esc stops a line.\n",
        );
        crate::debugcon::write_str("[wisp] interactive prompt started\n");
        let mut session = wisp::interp::Session::new();
        let mut pending = String::new();
        loop {
            console.set_fg(gfx::ACCENT);
            console.write_str(if pending.is_empty() { "wisp> " } else { "...   " });
            console.set_fg(gfx::FOREGROUND);
            keyboard::clear_stop_request();
            // A first line reads like the shell's own prompt (Esc erases
            // it); a continuation line returns on Esc, which abandons the
            // whole unfinished input.
            let mode = if pending.is_empty() { LineMode::Prompt } else { LineMode::Program };
            let line = read_line(console, mode, Some(&mut self.wisp_history));
            console.newline();
            if mode == LineMode::Program && keyboard::stop_requested() {
                keyboard::clear_stop_request();
                pending.clear();
                console.write_str("(unfinished input discarded)\n");
                continue;
            }
            if pending.is_empty() {
                match line.trim() {
                    "" => continue,
                    "exit" | "quit" => break,
                    "vars" => {
                        list_definitions(&session, console);
                        continue;
                    }
                    _ => {}
                }
            }
            if let Err(message) = wisp::append_interactive_line(&mut pending, &line) {
                pending.clear();
                console.set_fg(gfx::ERROR);
                let _ = writeln!(console, "wisp: {message} (unfinished input discarded)");
                console.set_fg(gfx::FOREGROUND);
                continue;
            }
            if wisp::open_brackets(&pending) > 0 {
                continue;
            }
            let source = core::mem::take(&mut pending);
            self.run_prompt_line(&mut session, &source, console);
        }
        drop(session);
        crate::debugcon::write_str("[wisp] interactive prompt ended\n");
        console.write_str("left the WISP prompt\n");
    }

    /// Parse and run one complete piece of interactive input, then show
    /// its value or its error.
    fn run_prompt_line(&mut self, session: &mut wisp::interp::Session, source: &str, console: &mut Console) {
        let result = wisp::parse_interactive(source).and_then(|program| {
            keyboard::clear_stop_request();
            let mut host = ShellHost {
                console: &mut *console,
                rng: &mut self.rng_state,
                save_disk: self.save_disk.as_ref(),
                last_usb_poll_tick: u64::MAX,
            };
            session.run_interactive(&mut host, &program)
        });
        keyboard::clear_stop_request();
        match result {
            Ok(Some(value)) if !matches!(value, Value::Nil) => {
                let _ = write!(console, "{}\n", value.to_echo_string());
            }
            Ok(_) => {}
            Err(e) => {
                let details = session.take_error_details();
                if e.message == wisp::interp::STOPPED_MESSAGE {
                    let _ = crate::debugcon::write_fmt(format_args!(
                        "[wisp] prompt input stopped by Esc at line {}\n",
                        e.line
                    ));
                }
                console.set_fg(gfx::ERROR);
                let _ = write!(console, "{}\n", e.to_detailed_string(&details));
                console.set_fg(gfx::FOREGROUND);
            }
        }
        // Everything a session builds stays alive until `exit`, so a long
        // session can fill the heap; every later line would then stop at
        // once with "out of memory". Say what to do about it.
        if allocator::free_bytes() < SCRIPT_HEAP_RESERVE {
            console.set_fg(gfx::ERROR);
            console.write_str("(this session holds most of the free heap -- 'exit' frees everything it built)\n");
            console.set_fg(gfx::FOREGROUND);
        }
    }

    /// `version`: what this build is, and which hardware protections are
    /// live this boot -- the things a bug report needs first.
    fn cmd_version(&self, console: &mut Console) {
        let _ = write!(
            console,
            "WISP OS v{} (x86_64 UEFI, no_std Rust)\n\
             memory protection: W^X, NX {}, kernel write-protect on, guard-paged stacks\n\
             clock: {} at {} Hz\n\
             networking: none (by design)\n",
            env!("CARGO_PKG_VERSION"),
            if paging::nx_enabled() { "on" } else { "unsupported by this CPU" },
            if lapic::timer_active() { "Local APIC timer" } else { "PIT" },
            clock::TICK_HZ,
        );
    }

    /// `mem`: heap occupancy and fragmentation, and physical frames.
    fn cmd_mem(&self, console: &mut Console) {
        let heap = allocator::stats();
        let used = heap.total - heap.free;
        let (free_frames, total_frames) = pmm::stats();
        let frame_kib = pmm::FRAME_BYTES / 1024;
        let _ = write!(
            console,
            "heap:   {} KiB used / {} KiB total, {} KiB free in {} block(s), largest {} KiB\n\
             frames: {} MiB free of {} MiB spanned ({} free 4 KiB frames)\n",
            used / 1024,
            heap.total / 1024,
            heap.free / 1024,
            heap.free_blocks,
            heap.largest_free / 1024,
            free_frames as u64 * frame_kib / 1024,
            total_frames as u64 * frame_kib / 1024,
            free_frames,
        );
    }

    fn cmd_uptime(&self, console: &mut Console) {
        let ms = clock::uptime_ms();
        let _ = write!(
            console,
            "up {}.{:03}s ({} ticks)\n",
            ms / 1000,
            ms % 1000,
            clock::ticks()
        );
    }

    fn cmd_date(&self, console: &mut Console) {
        let tz = read_tz_offset_minutes(self.save_disk.as_ref());
        match crate::rtc::now(tz) {
            Some(dt) => {
                let _ = writeln!(console, "{}", dt.format_iso(tz));
            }
            None => {
                console.set_fg(gfx::ERROR);
                console.write_str("date: real-time clock unavailable\n");
                console.set_fg(gfx::FOREGROUND);
            }
        }
    }

    fn flush_active_disk(&self) {
        if let Some(disk) = self.save_disk.as_ref().filter(|d| d.is_mounted()) {
            let _ = unsafe { disk.hba().flush_cache() };
        }
    }

    fn cmd_reboot(&self, console: &mut Console) -> ! {
        console.write_str("Rebooting...\n");
        self.flush_active_disk();
        crate::power::reboot()
    }

    fn cmd_poweroff(&self, console: &mut Console) {
        console.write_str("Powering off...\n");
        self.flush_active_disk();
        crate::power::poweroff();
        console.set_fg(gfx::ERROR);
        console.write_str("poweroff: firmware could not power off the machine; use the power button\n");
        console.set_fg(gfx::FOREGROUND);
    }

    fn cmd_halt(&self, console: &mut Console) -> ! {
        self.flush_active_disk();
        console.write_str("System halted. It is now safe to turn off the machine.\n");
        crate::power::halt()
    }
}

/// Free heap a running script may not dip below: when it does, the
/// interpreter stops the script (see `wisp::interp::Host::memory_low`)
/// while there is still room to report the error and reclaim what the
/// script built. Comfortably larger than any single allocation a script
/// can request in one step (`wisp::value`'s string/list/display caps).
const SCRIPT_HEAP_RESERVE: usize = 1536 * 1024;

/// The interactive prompt's `vars`: the session's globals and functions.
fn list_definitions(session: &wisp::interp::Session, console: &mut Console) {
    let globals: alloc::vec::Vec<&str> = session.global_names().collect();
    let functions: alloc::vec::Vec<&str> = session.function_names().collect();
    if globals.is_empty() && functions.is_empty() {
        console.write_str("(nothing defined yet)\n");
        return;
    }
    if !globals.is_empty() {
        let _ = write!(console, "globals: {}\n", globals.join(", "));
    }
    if !functions.is_empty() {
        let _ = write!(console, "functions: {}\n", functions.join(", "));
    }
}

/// Auto-append `.wisp` for snapshot lookup when the user omitted an extension.
fn resolve_program_filename(name: &str) -> String {
    if name.contains('.') {
        name.to_string()
    } else {
        format!("{name}.wisp")
    }
}

/// Who is reading a line, which decides what Esc does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineMode {
    /// The shell's own `>` prompt: Esc erases everything typed so far on
    /// this line (and is otherwise harmless -- there is nothing to stop).
    Prompt,
    /// A WISP program's `input()`: Esc ends the read immediately so the
    /// program can be stopped (see `builtins::builtin_input`).
    Program,
}

/// Read one line of text from the keyboard, echoed and editable (see
/// `line_editor`: Left/Right/Home/End/Backspace/Delete, and Up/Down
/// through `history` when there is one), blocking -- idling the CPU
/// between keystrokes via `keyboard::wait_for_key` -- until Enter is
/// pressed. Shared by the shell's own prompt, the `wisp>` prompt and the
/// WISP `input()` builtin, so all of them edit alike -- except for Esc;
/// see [`LineMode`].
const SHELL_COMMANDS: &[&str] = &[
    "cat", "clear", "cp", "date", "delete", "disk", "disks", "dmesg", "echo", "edit", "export",
    "format", "halt", "help", "ide", "keymap", "keys", "load", "ls", "lspci", "mem", "mv",
    "poweroff", "reboot", "rm", "run", "save", "uptime", "version", "wisp",
];

const KEYMAP_NAMES: &[&str] = &["us", "uk", "de", "fr", "es", "dvorak", "colemak"];

fn read_shell_prompt_line(
    console: &mut Console,
    history: &mut History,
    // Builds the Tab-completion candidate list. Called only when the user
    // actually presses Tab: computing it sweeps every save-slot header off
    // the disk, which would otherwise be paid on every plain Enter.
    programs: &mut dyn FnMut() -> Vec<String>,
) -> String {
    let mut next_key = || {
        let key = keyboard::wait_for_key();
        if key == keyboard::ESC {
            keyboard::clear_stop_request();
        }
        key
    };
    let mut completer = |prefix: &str| {
        line_editor::complete_shell_prefix(prefix, SHELL_COMMANDS, &programs(), KEYMAP_NAMES)
    };
    match line_editor::read_line_with_completer(
        console,
        &mut next_key,
        Some(history),
        true,
        Some(&mut completer),
    ) {
        line_editor::Outcome::Line(line) | line_editor::Outcome::Escaped(line) => line,
    }
}

/// Every completable program/app name: bundled apps (with and without the
/// `.wisp` suffix) plus the names stored on the save disk, sorted and
/// deduplicated. `BTreeSet` does both in one pass.
fn completable_program_names(
    apps: &[(String, String)],
    save_disk: Option<&save_format::SaveDisk>,
) -> Vec<String> {
    let mut out = alloc::collections::BTreeSet::new();
    for (file, _) in apps {
        out.insert(String::from(file.strip_suffix(".wisp").unwrap_or(file.as_str())));
        out.insert(file.clone());
    }
    if let Ok(saved) = crate::projects::list(save_disk) {
        for name in saved {
            out.insert(format!("{name}.wisp"));
            out.insert(name);
        }
    }
    out.into_iter().collect()
}

fn extract_app_description(source: &str, max_chars: usize) -> Option<String> {
    let first = source.lines().next()?.trim();
    let comment = first.strip_prefix('#')?.trim();
    if comment.is_empty() {
        return None;
    }
    let body = if let Some((_, after_dash)) = comment.split_once(" -- ") {
        after_dash.trim()
    } else if let Some((_, after_colon)) = comment.split_once(':') {
        after_colon.trim()
    } else {
        comment
    };
    if body.is_empty() {
        return None;
    }
    let mut out = String::new();
    for ch in body.chars().take(max_chars) {
        out.push(ch);
    }
    Some(out)
}

fn read_line(console: &mut Console, mode: LineMode, history: Option<&mut History>) -> String {
    let mut next_key = || {
        let key = keyboard::wait_for_key();
        if key == keyboard::ESC && mode == LineMode::Prompt {
            // Nothing is running to stop; don't let this Esc linger and
            // stop the next program the instant it starts. (`cmd_run`
            // clears it too -- belt and braces.)
            keyboard::clear_stop_request();
        }
        key
    };
    match line_editor::read_line(console, &mut next_key, history, mode == LineMode::Prompt) {
        line_editor::Outcome::Line(line) | line_editor::Outcome::Escaped(line) => line,
    }
}

/// Seed the `rand()` PRNG from the CPU's cycle counter. Not
/// cryptographically secure -- see `docs/WISP_LANGUAGE.md` -- just varied
/// enough run to run for game mechanics.
fn seed_rng() -> u64 {
    let ticks = unsafe { core::arch::x86_64::_rdtsc() };
    if ticks == 0 {
        // xorshift64 requires a nonzero state; astronomically unlikely in
        // practice, but a fixed fallback keeps `rand()` well-defined
        // regardless.
        0x9E3779B97F4A7C15
    } else {
        ticks
    }
}

fn next_rand_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Shared execution path for the shell and Studio, with a fresh session.
pub(crate) fn run_program_source(source: &str, console: &mut Console, rng: &mut u64, save_disk: Option<&save_format::SaveDisk>) -> Result<(), wisp::WispError> {
    keyboard::clear_stop_request();
    let mut host = ShellHost { console, rng, save_disk, last_usb_poll_tick: u64::MAX };
    let result = wisp::run_source(source, &mut host);
    keyboard::clear_stop_request();
    result
}

pub(crate) fn run_program_source_detailed(
    source: &str,
    console: &mut Console,
    rng: &mut u64,
    save_disk: Option<&save_format::SaveDisk>,
) -> Result<(), (wisp::WispError, wisp::ErrorDetails)> {
    // Esc and queued program input must not leak between runs or into the editor.
    keyboard::clear_stop_request();
    let mut host = ShellHost { console, rng, save_disk, last_usb_poll_tick: u64::MAX };
    let result = wisp::run_source_detailed(source, &mut host);
    keyboard::clear_stop_request();
    result
}

/// Bridges interpreter I/O to the shell's drivers for the duration of a run.
struct ShellHost<'a> {
    console: &'a mut Console,
    rng: &'a mut u64,
    save_disk: Option<&'a save_format::SaveDisk>,
    /// The tick at which the USB keyboard was last polled for Esc by
    /// [`wisp::interp::Host::stop_requested`]; see that method.
    last_usb_poll_tick: u64,
}

impl wisp::interp::Host for ShellHost<'_> {
    fn print(&mut self, s: &str) {
        self.console.write_str(s);
    }

    fn input(&mut self, prompt: &str) -> String {
        self.console.write_str(prompt);
        let line = read_line(self.console, LineMode::Program, None);
        self.console.newline();
        line
    }

    fn clear(&mut self) {
        self.console.clear();
    }

    fn sleep_ms(&mut self, ms: u64) {
        // Wakes every tick to check for Esc (polling the USB keyboard, which
        // has no interrupt of its own), so a long `sleep_ms()` stops within
        // 10 ms of the key instead of at the end of the sleep.
        clock::sleep_ms_unless(ms, || {
            usb_hid::poll();
            keyboard::stop_requested()
        });
    }

    fn stop_requested(&mut self) -> bool {
        // The PS/2 keyboard raises the flag from its interrupt handler; the
        // USB keyboard only reports when polled. Poll it at most once per
        // timer tick -- often enough that Esc is noticed within 10 ms, and
        // rare enough that a tight WISP loop (which calls this every
        // iteration) is not slowed by MMIO traffic.
        let now = clock::ticks();
        if now != self.last_usb_poll_tick {
            self.last_usb_poll_tick = now;
            usb_hid::poll();
        }
        keyboard::stop_requested()
    }

    fn memory_low(&mut self) -> bool {
        allocator::free_bytes() < SCRIPT_HEAP_RESERVE
    }

    fn time_ms(&mut self) -> u64 {
        clock::uptime_ms()
    }

    fn rand_u64(&mut self) -> u64 {
        next_rand_u64(self.rng)
    }

    fn save(&mut self, key: &str, value: &Value) -> Result<(), &'static str> {
        self.save_disk.ok_or("no save disk selected (use 'disks' and 'disk <n>')")?.save(key, value)
    }

    fn load(&mut self, key: &str) -> Result<Option<Value>, &'static str> {
        self.save_disk.ok_or("no save disk selected (use 'disks' and 'disk <n>')")?.load(key)
    }

    // ---- WISP v2: pixel/graphics primitives ----------------------------
    //
    // Pure delegation to `Console`'s own graphics methods (`gfx.rs`),
    // which do the actual bounds-checked pixel work; the only thing this
    // layer adds is unpacking the WISP-level `0xRRGGBB` `u32` (already
    // validated by `wisp::builtins::expect_color`) into the `gfx::Color`
    // every `Console` drawing method takes.

    fn screen_width(&self) -> usize {
        self.console.width_px()
    }

    fn screen_height(&self) -> usize {
        self.console.height_px()
    }

    fn plot(&mut self, x: i64, y: i64, color: u32) {
        self.console.plot_pixel(x, y, gfx::Color::from_rgb24(color));
    }

    fn draw_rect(&mut self, x: i64, y: i64, w: usize, h: usize, color: u32) {
        self.console
            .draw_rect_filled(x, y, w, h, gfx::Color::from_rgb24(color));
    }

    fn draw_line(&mut self, x1: i64, y1: i64, x2: i64, y2: i64, color: u32) {
        self.console
            .draw_line(x1, y1, x2, y2, gfx::Color::from_rgb24(color));
    }

    fn fill_screen(&mut self, color: u32) {
        self.console.fill_screen(gfx::Color::from_rgb24(color));
    }

    fn now_datetime(&mut self) -> Option<(i64, u8, u8, u8, u8, u8)> {
        let tz = read_tz_offset_minutes(self.save_disk);
        crate::rtc::now(tz).map(|dt| (dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second))
    }

    fn beep(&mut self, hz: u32, ms: u64) {
        crate::pit::beep(hz, ms, || {
            usb_hid::poll();
            keyboard::stop_requested()
        });
    }

    fn load_module(&mut self, name: &str) -> Result<Option<String>, String> {
        Ok(crate::fs::find_lib_source(name))
    }

    fn file_write(&mut self, name: &str, text: &str) -> Result<(), &'static str> {
        let disk = self
            .save_disk
            .ok_or("no save disk selected (use 'disks' and 'disk <n>')")?;
        disk.save_chained(&format!("file.{name}"), &Value::Str(Rc::new(String::from(text))))
    }

    fn file_list(&mut self) -> Result<Vec<String>, &'static str> {
        let disk = self
            .save_disk
            .ok_or("no save disk selected (use 'disks' and 'disk <n>')")?;
        let mut out = Vec::new();
        for (key, _) in disk.keys()? {
            if let Some(name) = key.strip_prefix("file.") {
                if !name.is_empty() {
                    out.push(String::from(name));
                }
            }
        }
        Ok(out)
    }

    fn file_delete(&mut self, name: &str) -> Result<bool, &'static str> {
        let disk = self
            .save_disk
            .ok_or("no save disk selected (use 'disks' and 'disk <n>')")?;
        disk.delete(&format!("file.{name}"))
    }
}

fn read_tz_offset_minutes(save_disk: Option<&save_format::SaveDisk>) -> i64 {
    let Some(disk) = save_disk.filter(|d| d.is_mounted()) else {
        return 0;
    };
    let parsed = match disk.load("sys.tz") {
        Ok(Some(Value::Int(mins))) => Some(mins),
        Ok(Some(Value::Str(s))) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed
        .filter(|&mins| (-14 * 60..=14 * 60).contains(&mins))
        .unwrap_or(0)
}
