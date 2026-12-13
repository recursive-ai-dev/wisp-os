//! Regression tests for CODEBASE_AUDIT.md findings that can be exercised
//! without hardware: AUD-01/04/12 (save-disk ownership, durability,
//! interrupted provisioning, via the volatile-cache disk model), AUD-08
//! (shared-graph blowup), AUD-09 (cycle reclamation), AUD-10 (stack depth)
//! and AUD-13 (UTF-8 literals).
//! 
//! Also tests for defects discovered during manual verification:
//! - UTF-8 BOM handling (Chapter 38)
//! - Line number propagation for literal conditions (Chapter 38)

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use wisp_host_tests::ahci::{Hba, SECTOR_SIZE};
use wisp_host_tests::save_format::{self, Probe, REGION_SECTORS, VALUE_MAX_LEN};
use wisp_host_tests::wisp::interp::Host;
use wisp_host_tests::wisp::value::{Value, MAX_DISPLAY_LEN, TRUNCATION_MARKER};
use wisp_host_tests::wisp::{self, WispError};

// ---- per-thread live-allocation accounting -------------------------------

struct Counting;

thread_local! {
    static LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LIVE_BYTES.try_with(|c| c.set(c.get() + layout.size() as isize));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE_BYTES.try_with(|c| c.set(c.get() - layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn live_bytes() -> isize {
    LIVE_BYTES.with(|c| c.get())
}

// ---- a host that records output -------------------------------------------

#[derive(Default)]
struct TestHost {
    out: String,
    saved: std::collections::BTreeMap<String, Vec<u8>>,
    /// When set, `rand_u64` returns this instead of the fixed 4, so tests
    /// can drive `rand()` through extreme draws.
    rand: Option<u64>,
}

impl Host for TestHost {
    fn print(&mut self, s: &str) {
        self.out.push_str(s);
    }
    fn input(&mut self, _prompt: &str) -> String {
        String::new()
    }
    fn clear(&mut self) {}
    fn sleep_ms(&mut self, _ms: u64) {}
    fn rand_u64(&mut self) -> u64 {
        self.rand.take().unwrap_or(4)
    }
    fn save(&mut self, key: &str, value: &Value) -> Result<(), &'static str> {
        let bytes = save_format::encode(value)?;
        self.saved.insert(key.to_string(), bytes);
        Ok(())
    }
    fn load(&mut self, _key: &str) -> Result<Option<Value>, &'static str> {
        Ok(None)
    }
    fn stop_requested(&mut self) -> bool {
        false
    }
    fn time_ms(&mut self) -> u64 {
        0
    }
    fn screen_width(&self) -> usize {
        640
    }
    fn screen_height(&self) -> usize {
        480
    }
    fn plot(&mut self, _x: i64, _y: i64, _color: u32) {}
    fn draw_rect(&mut self, _x: i64, _y: i64, _w: usize, _h: usize, _color: u32) {}
    fn draw_line(&mut self, _x1: i64, _y1: i64, _x2: i64, _y2: i64, _color: u32) {}
    fn fill_screen(&mut self, _color: u32) {}
}

fn run(src: &str) -> (Result<(), WispError>, TestHost) {
    let mut host = TestHost::default();
    let r = wisp::run_source(src, &mut host);
    (r, host)
}

fn run_ok(src: &str) -> String {
    let (r, host) = run(src);
    if let Err(e) = r {
        panic!("script failed: {e}\n--- output ---\n{}", host.out);
    }
    host.out
}

fn run_err(src: &str) -> String {
    match run(src).0 {
        Ok(()) => panic!("script unexpectedly succeeded"),
        Err(e) => e.to_display_string(),
    }
}

/// Run `f` on a thread with a stack smaller than the kernel's 1 MiB
/// mainline stack: the interpreter's limits must keep every script within
/// this, leaving the rest as margin for the UEFI target's somewhat larger
/// frames and the shell's own frames underneath the interpreter.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(640 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .expect("thread overflowed its stack or panicked")
}

// ---- AUD-13: UTF-8 string literals ---------------------------------------

#[test]
fn utf8_literals_keep_their_bytes() {
    let out = run_ok(
        r#"
        print("é", len("é"));
        print("日本", len("日本"));
        print("🙂", len("🙂"));
        print("a\tb\"é\\", len("a\tb\"é\\"));
        "#,
    );
    assert_eq!(out, "é 2\n日本 6\n🙂 4\na\tb\"é\\ 7\n");
}

#[test]
fn utf8_literals_round_trip_through_save_encoding() {
    let (r, host) = run(r#"save("k", ["é", "🙂"]);"#);
    r.unwrap();
    let bytes = &host.saved["k"];
    assert!(bytes.windows(2).any(|w| w == "é".as_bytes()));
    assert!(bytes.windows(4).any(|w| w == "🙂".as_bytes()));
}

// ---- AUD-08: shared list graphs ------------------------------------------

const DOUBLING: &str = r#"
    let v = [0];
    let i = 0;
    while i < 22 {
        v = [v, v];
        i = i + 1;
    }
"#;

#[test]
fn print_of_exponential_graph_is_bounded() {
    let out = run_ok(&format!("{DOUBLING} print(v);"));
    assert!(out.len() <= MAX_DISPLAY_LEN + TRUNCATION_MARKER.len() + 1);
    assert!(out.trim_end().ends_with(TRUNCATION_MARKER));
}

#[test]
fn str_of_exponential_graph_is_an_error() {
    let msg = run_err(&format!("{DOUBLING} let s = str(v);"));
    assert!(msg.contains("str()"), "{msg}");
}

#[test]
fn save_of_exponential_graph_is_rejected_within_budget() {
    let src = format!("{DOUBLING} save(\"wide\", v);");
    let before = live_bytes();
    let ok = run_err(&src).contains("too large");
    assert_eq!(live_bytes(), before, "rejected save leaked memory");
    assert!(ok);
}

#[test]
fn equality_of_distinct_shared_graphs_is_fast() {
    let out = run_ok(
        r#"
        let a = [0];
        let b = [0];
        let i = 0;
        while i < 40 {
            a = [a, a];
            b = [b, b];
            i = i + 1;
        }
        print(a == b);
        push(b, 1);
        print(a == b);
        "#,
    );
    assert_eq!(out, "true\nfalse\n");
}

#[test]
fn cyclic_lists_compare_by_structure() {
    let out = run_ok(
        r#"
        let a = [1];
        push(a, a);
        let b = [1];
        push(b, b);
        let c = [2];
        push(c, c);
        print(a == b, a == c, a != c);
        "#,
    );
    assert_eq!(out, "true false true\n");
}

#[test]
fn encode_respects_value_max_len() {
    let s = "x".repeat(VALUE_MAX_LEN);
    let v = Value::Str(std::rc::Rc::new(s));
    assert!(save_format::encode(&v).is_err());
    let s = "x".repeat(VALUE_MAX_LEN - 5);
    let v = Value::Str(std::rc::Rc::new(s));
    assert_eq!(save_format::encode(&v).unwrap().len(), VALUE_MAX_LEN);
}

// ---- AUD-09: cycles are reclaimed ----------------------------------------

#[test]
fn cyclic_garbage_is_freed_when_the_run_ends() {
    let script = r#"
        let i = 0;
        while i < 5000 {
            let a = [];
            push(a, a);
            let b = [a];
            push(a, b);
            i = i + 1;
        }
        let keep = [1, 2, 3];
        push(keep, keep);
    "#;
    // Warm up any one-time allocations, then measure.
    run_ok(script);
    let before = live_bytes();
    for _ in 0..3 {
        run_ok(script);
    }
    assert_eq!(live_bytes(), before, "cyclic lists leaked across runs");
}

#[test]
fn deep_value_chains_drop_without_recursing() {
    on_small_stack(|| {
        run_ok(
            r#"
            let v = [];
            let i = 0;
            while i < 200000 {
                v = [v];
                i = i + 1;
            }
            v = nil;
            "#,
        );
    });
}

// ---- AUD-10: native stack depth ------------------------------------------

#[test]
fn deep_parentheses_are_a_parse_error() {
    // Stay below the lexer budget so this still exercises the independent
    // syntax-depth guard. Oversized token streams have their own tests.
    let src = format!("let x = {}1{};", "(".repeat(8000), ")".repeat(8000));
    let msg = on_small_stack(move || run_err(&src));
    assert!(msg.contains("nested too deeply"), "{msg}");
}

#[test]
fn long_flat_chain_is_a_parse_error() {
    let src = format!("let x = 1{};", " + 1".repeat(15000));
    let msg = on_small_stack(move || run_err(&src));
    assert!(msg.contains("nested too deeply"), "{msg}");
}

#[test]
fn deep_unary_and_blocks_are_parse_errors() {
    let src = format!("let x = {}true;", "not ".repeat(20000));
    assert!(on_small_stack(move || run_err(&src)).contains("nested too deeply"));
    let src = format!("{}{}", "if true { ".repeat(5000), "}".repeat(5000));
    assert!(on_small_stack(move || run_err(&src)).contains("nested too deeply"));
}

#[test]
fn moderate_chains_still_parse() {
    let src = format!("print(1{});", " + 1".repeat(100));
    assert_eq!(run_ok(&src), "101\n");
}

#[test]
fn recursion_to_the_documented_limit_still_works() {
    let out = on_small_stack(|| {
        run_ok(
            r#"
            fn down(n) {
                if n == 0 {
                    return 0;
                }
                return 1 + down(n - 1);
            }
            print(down(250));
            "#,
        )
    });
    assert_eq!(out, "250\n");
}

#[test]
fn nested_loops_inside_deep_recursion_are_a_clean_error() {
    // The costliest unit of the nesting budget: a `while` body per level.
    let body = format!("{}return f(n + 1);{}", "while true { ".repeat(50), "}".repeat(50));
    let src = format!("fn f(n) {{ {body} return 0; }} f(0);");
    let msg = on_small_stack(move || run_err(&src));
    assert!(msg.contains("stack overflow"), "{msg}");
}

#[test]
fn nested_for_loops_inside_deep_recursion_are_a_clean_error() {
    // A `for` body's native frames are larger than a `while` body's; the
    // interpreter charges it two nesting units so this still ends in a
    // WISP error, not a stack overflow.
    let body = format!("{}return f(n + 1);{}", "for x in [1] { ".repeat(60), "}".repeat(60));
    let src = format!("fn f(n) {{ {body} return 0; }} f(0);");
    let msg = on_small_stack(move || run_err(&src));
    assert!(msg.contains("stack overflow"), "{msg}");
    // And mixed with slices and string indexing in the recursion.
    let body = format!("{}return f(n + 1)[0:1][0];{}", "for c in \"ab\"[0:1] { ".repeat(60), "}".repeat(60));
    let src = format!("fn f(n) {{ {body} return \"z\"; }} f(0);");
    let msg = on_small_stack(move || run_err(&src));
    assert!(msg.contains("stack overflow"), "{msg}");
}

#[test]
fn runaway_recursion_is_a_clean_error() {
    let msg = on_small_stack(|| run_err("fn f(n) { return f(n + 1); } f(0);"));
    assert!(msg.contains("stack overflow"), "{msg}");
}

#[test]
fn deep_expressions_inside_deep_recursion_are_a_clean_error() {
    // Each call sits under a ~50-level expression: under the parser's
    // limit, and under the call limit, but not under both combined.
    let deep = format!("{}f(n + 1){}", "(1 + ".repeat(50), ")".repeat(50));
    let src = format!("fn f(n) {{ if n > 250 {{ return 0; }} return {deep}; }} f(0);");
    let msg = on_small_stack(move || run_err(&src));
    assert!(msg.contains("stack overflow"), "{msg}");
}

// ---- growth caps ---------------------------------------------------------

#[test]
fn string_doubling_is_capped() {
    let msg = run_err(r#"let s = "x"; while true { s = s + s; }"#);
    assert!(msg.contains("string is too long"), "{msg}");
}

#[test]
fn list_growth_is_capped() {
    let msg = run_err("let l = []; while true { push(l, 0); }");
    assert!(msg.contains("list is full"), "{msg}");
}

// ---- bundled programs still parse ----------------------------------------

#[test]
fn bundled_apps_lex_and_parse() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../esp/APPS");
    let mut n = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("wisp") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        let tokens = wisp::lexer::lex(&src).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        wisp::parser::parse(&tokens).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        n += 1;
    }
    assert!(n >= 10);
}

// ---- AUD-01/04/12: save-disk ownership and durability --------------------

const DISK_SECTORS: usize = 2048;

fn sector(fill: u8) -> [u8; SECTOR_SIZE as usize] {
    [fill; SECTOR_SIZE as usize]
}

#[test]
fn probe_never_writes_and_rejects_foreign_disks() {
    let hba = Hba::new(DISK_SECTORS);
    assert!(matches!(unsafe { save_format::probe(&hba, hba.total_sectors()) }, Ok(Probe::Blank)));

    let mut mbr = sector(0);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    hba.seed(0, &mbr);
    let before = hba.media();
    assert!(matches!(unsafe { save_format::probe(&hba, hba.total_sectors()) }, Ok(Probe::Foreign)));
    assert_eq!(hba.writes.get(), 0);
    assert_eq!(hba.media(), before);

    // Damaged magic is foreign, not "reformat me".
    let mut damaged = sector(0);
    damaged[..9].copy_from_slice(b"WISPSAVE2");
    hba.seed(0, &damaged);
    assert!(matches!(unsafe { save_format::probe(&hba, hba.total_sectors()) }, Ok(Probe::Foreign)));
    assert_eq!(hba.writes.get(), 0);
}

#[test]
fn probe_rejects_unsupported_versions_and_geometry() {
    let hba = Hba::new(DISK_SECTORS);
    unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
    let mut sb = [0u8; SECTOR_SIZE as usize];
    unsafe { hba.read_sector(0, &mut sb) }.unwrap();
    // Version 0 and any version past the current one are unsupported; so
    // is any other geometry. (Versions 1 and 2 are both read: see the
    // save-format v2 tests below.)
    for (offset, value) in [(9usize, 0u8), (9, 3), (9, 0xFF), (10, 63), (12, 0xFF)] {
        let mut bad = sb;
        bad[offset] = value;
        hba.seed(0, &bad);
        assert!(matches!(
            unsafe { save_format::probe(&hba, hba.total_sectors()) },
            Ok(Probe::Unsupported)
        ));
    }
}

#[test]
fn provisioning_writes_only_its_region() {
    let hba = Hba::new(DISK_SECTORS);
    for lba in 0..DISK_SECTORS as u64 {
        hba.seed(lba, &sector(0xEE));
    }
    unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
    let media = hba.media();
    for (lba, s) in media.iter().enumerate() {
        if lba as u64 >= REGION_SECTORS {
            assert_eq!(*s, sector(0xEE), "sector {lba} outside the region was modified");
        }
    }
    assert!(matches!(unsafe { save_format::probe(&hba, hba.total_sectors()) }, Ok(Probe::Formatted)));
}

#[test]
fn interrupted_provisioning_is_never_accepted() {
    // Fail at every write of a provisioning run, then lose power. Two
    // starting points: a disk full of foreign data (first-time format,
    // the AUD-12 scenario) and an existing store holding a value.
    let total_writes = {
        let hba = Hba::new(DISK_SECTORS);
        unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
        hba.writes.get()
    };
    for existing_store in [false, true] {
        for fail_at in 0..total_writes {
            let hba = Hba::new(DISK_SECTORS);
            for lba in 0..DISK_SECTORS as u64 {
                hba.seed(lba, &sector(0xA5));
            }
            if existing_store {
                unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
                unsafe { save_format::save(&hba, "stale", &Value::Int(7)) }.unwrap();
            }
            let before = hba.media();
            hba.writes.set(0);
            hba.fail_write_at.set(Some(fail_at));
            assert!(unsafe { save_format::provision(&hba, hba.total_sectors()) }.is_err());
            hba.power_loss();
            hba.fail_write_at.set(None);

            let probe = unsafe { save_format::probe(&hba, hba.total_sectors()) }.unwrap();
            // Formatted is acceptable only if the failed run changed
            // nothing durable (the old store is then still intact).
            if probe == Probe::Formatted {
                assert!(
                    existing_store && hba.media() == before,
                    "partially provisioned disk accepted (failure at write {fail_at}, existing={existing_store})"
                );
            }
        }
    }
}

#[test]
fn successful_save_survives_power_loss() {
    let hba = Hba::new(DISK_SECTORS);
    unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
    hba.power_loss();
    assert!(matches!(unsafe { save_format::probe(&hba, hba.total_sectors()) }, Ok(Probe::Formatted)));

    unsafe { save_format::save(&hba, "greeting", &Value::Str(std::rc::Rc::new("hi".into()))) }.unwrap();
    hba.power_loss();
    let v = unsafe { save_format::load(&hba, "greeting") }.unwrap().expect("value lost");
    assert_eq!(v.to_display_string(), "hi");
}

#[test]
fn failed_flush_is_reported_not_swallowed() {
    let hba = Hba::new(DISK_SECTORS);
    unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
    hba.fail_flush.set(true);
    assert!(unsafe { save_format::save(&hba, "k", &Value::Int(1)) }.is_err());
}

#[test]
fn save_disk_refuses_io_until_formatted() {
    let disk = save_format::SaveDisk::new(Hba::new(DISK_SECTORS), DISK_SECTORS as u64, false);
    let err = disk.save("k", &Value::Int(1)).unwrap_err();
    assert!(err.contains("not formatted"), "{err}");
    assert!(disk.load("k").is_err());
    assert_eq!(disk.hba().writes.get(), 0);
    assert_eq!(disk.hba().reads.get(), 0);

    let mut disk = disk;
    disk.format().unwrap();
    disk.save("k", &Value::Int(1)).unwrap();
    assert_eq!(disk.load("k").unwrap().unwrap().to_display_string(), "1");
}

// ---- Chapter 38 defects: UTF-8 BOM and line number propagation ---------

/// UTF-8 BOM (0xEF 0xBB 0xBF) at the start of a file should be silently skipped
#[test]
fn utf8_bom_is_skipped() {
    // The UTF-8 BOM as a string (it's valid UTF-8)
    let bom = "\u{FEFF}";
    let src = format!("{bom}print(\"hello\");");
    assert_eq!(run_ok(&src), "hello\n");
}

/// UTF-8 BOM followed by actual code on the same line
#[test]
fn utf8_bom_with_code_on_same_line() {
    let bom = "\u{FEFF}";
    let src = format!("{bom}let x = 42; print(x);");
    assert_eq!(run_ok(&src), "42\n");
}

/// UTF-8 BOM with multiline code
#[test]
fn utf8_bom_multiline() {
    let bom = "\u{FEFF}";
    let src = format!("{bom}print(\"line1\");\nprint(\"line2\");");
    assert_eq!(run_ok(&src), "line1\nline2\n");
}

/// Ordinary UTF-8 without BOM still works
#[test]
fn ordinary_utf8_without_bom() {
    assert_eq!(run_ok("print(\"hello\");"), "hello\n");
}

/// Non-ASCII characters work normally (with or without BOM)
#[test]
fn non_ascii_characters_with_and_without_bom() {
    let bom = "\u{FEFF}";
    let src_without = "print(\"é\");";
    let src_with = format!("{bom}print(\"é\");");
    assert_eq!(run_ok(src_without), "é\n");
    assert_eq!(run_ok(&src_with), "é\n");
}

/// Literal conditions report their actual line number, not line 0
#[test]
fn bare_literal_condition_reports_correct_line() {
    // Line 1: while with a bare literal should report line 1, not line 0
    let src = "while 5 { }";
    let msg = run_err(src);
    assert!(msg.contains("line 1"), "Expected 'line 1' in error message, got: {msg}");
    assert!(!msg.contains("line 0"), "Should not contain 'line 0' in error message, got: {msg}");
}

/// Literal conditions on different lines report their actual line
#[test]
fn bare_literal_condition_on_line_3() {
    let src = "let x = 1;\nlet y = 2;\nwhile 5 { }";
    let msg = run_err(src);
    assert!(msg.contains("line 3"), "Expected 'line 3' in error message, got: {msg}");
    assert!(!msg.contains("line 0"), "Should not contain 'line 0' in error message, got: {msg}");
}

/// String literal in condition reports correct line
#[test]
fn string_literal_condition_reports_correct_line() {
    let src = "if \"hello\" { }";
    let msg = run_err(src);
    assert!(msg.contains("line 1"), "Expected 'line 1' in error message, got: {msg}");
    assert!(!msg.contains("line 0"), "Should not contain 'line 0' in error message, got: {msg}");
}

/// Boolean literal in condition still works correctly
#[test]
fn boolean_literal_condition_works() {
    let src = "if true { print(\"yes\"); }";
    assert_eq!(run_ok(src), "yes\n");
}

/// Nil literal in condition reports correct line
#[test]
fn nil_literal_condition_reports_correct_line() {
    let src = "while nil { }";
    let msg = run_err(src);
    assert!(msg.contains("line 1"), "Expected 'line 1' in error message, got: {msg}");
    assert!(!msg.contains("line 0"), "Should not contain 'line 0' in error message, got: {msg}");
}

/// Multiline program with error on later line
#[test]
fn multiline_error_reporting() {
    let src = "let a = 1;\nlet b = 2;\nlet c = 3;\nif 42 { print(\"should not reach\"); }";
    let msg = run_err(src);
    assert!(msg.contains("line 4"), "Expected 'line 4' in error message, got: {msg}");
    assert!(!msg.contains("line 0"), "Should not contain 'line 0' in error message, got: {msg}");
}

#[test]
fn combined_grammar_paths_cannot_hide_ast_depth() {
    for suffix in ["[0]".repeat(60), "()".repeat(60), " + 1".repeat(60), "[:]".repeat(60)] {
        let mut source = "0".to_owned();
        for _ in 0..60 {
            source = format!("({source}){suffix}");
        }
        source.push(';');
        let problem = on_small_stack(move || {
            wisp::parser::parse(&wisp::lexer::lex(&source).unwrap()).unwrap_err()
        });
        assert!(problem.message.contains("nested too deeply"), "{problem}");
    }
}

#[test]
fn combined_tree_depth_accounts_for_lambda_bodies_and_blocks() {
    for wrap in [0, 1, 2] {
        let mut source = "0".to_owned();
        for _ in 0..40 {
            source = match wrap {
                0 => format!("(fn () {{ return {source}; }})()()()"),
                1 => format!("[({source})][0][0][0]"),
                _ => format!("{{0: ({source})}}[0][0][0]"),
            };
        }
        source.push(';');
        let problem = on_small_stack(move || {
            wisp::parser::parse(&wisp::lexer::lex(&source).unwrap()).unwrap_err()
        });
        assert!(problem.message.contains("nested too deeply"), "{problem}");
    }
}

#[test]
fn accepted_combined_trees_drop_on_a_small_stack() {
    let source = format!("({}){};", "(0)".to_owned() + &"[0]".repeat(50), "()".repeat(50));
    on_small_stack(move || {
        let tokens = wisp::lexer::lex(&source).unwrap();
        let program = wisp::parser::parse(&tokens).unwrap();
        drop(program);
        drop(tokens);
    });
}

// ---- polishing pass (v1.5.1): rand() span overflow, pcall sentinel strings -

/// `rand(lo, hi)` across (nearly) the full i64 span: the draw is computed in
/// i128, so an offset that does not fit in i64 (here `u64::MAX % 2^64` under
/// the old `offset as i64` cast) must still produce a value inside
/// `[lo, hi]` -- not panic under overflow checks, and not wrap out of range.
#[test]
fn rand_over_a_span_wider_than_i64_stays_in_range() {
    let mut host = TestHost::default();
    host.rand = Some(u64::MAX);
    let src = concat!(
        "let lo = 0 - 9223372036854775807 - 1;",
        "let hi = 9223372036854775807;",
        "let r = rand(lo, hi);",
        "if r >= lo and r <= hi { print(\"in range\"); } else { print(\"out of range\"); }",
    );
    let r = wisp::run_source(src, &mut host);
    if let Err(e) = r {
        panic!("script failed: {e}\n--- output ---\n{}", host.out);
    }
    assert_eq!(host.out, "in range\n");
}

/// A user `error()` whose message happens to equal one of the interpreter's
/// own sentinel strings is an ordinary error: `pcall` must catch it, not
/// re-raise it. Uncatchability is a raise-site property (the uncatchable
/// flag), not a property of the message text.
#[test]
fn error_with_a_sentinel_message_is_still_catchable_by_pcall() {
    for sentinel in ["stopped (Esc pressed)", "out of memory (the script used up the heap reserve and was stopped)"] {
        let src = format!(
            "let r = pcall(fn () {{ error({sentinel:?}); }}); \
             if r[\"ok\"] {{ print(\"unexpected ok\"); }} else {{ print(\"caught:\", r[\"error\"]); }}",
        );
        let out = run_ok(&src);
        assert_eq!(out, format!("caught: {sentinel}\n"), "sentinel: {sentinel}");
    }
}

// ---- polishing pass (v1.5.1): save-format hardening ------------------------

const TEST_OFF_GENERATION: usize = 1 + 32 + 4 + 4; // state + key + len + checksum

/// A winner whose generation field was corrupted to `u64::MAX` must not
/// permanently brick its key. Readers skip that copy (an older intact copy
/// wins, or the key reads as absent), and an explicit overwrite repairs the
/// key -- instead of every future save failing with "generation counter
/// exhausted", which is what deriving the new generation from the corrupt
/// winner's own field did.
#[test]
fn a_generation_overflow_winner_never_bricks_its_key() {
    let hba = Hba::new(2048);
    unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
    unsafe { save_format::save(&hba, "k", &Value::Int(1)) }.unwrap();
    unsafe { save_format::save(&hba, "k", &Value::Int(2)) }.unwrap();

    // Corrupt the generation-2 winner (the second save's slot). The
    // generation field sits inside the header checksum span, so this
    // corrupts the checksum too -- exactly the crash-mid-save-plus-bit-flip
    // state the repair path is for.
    let mut winner_lba = None;
    for slot in 0..2u64 {
        let mut sector = [0u8; 512];
        unsafe { hba.read_sector(1 + slot * 8, &mut sector) }.unwrap();
        let generation = u64::from_le_bytes(
            sector[TEST_OFF_GENERATION..TEST_OFF_GENERATION + 8].try_into().unwrap(),
        );
        if generation == 2 {
            sector[TEST_OFF_GENERATION..TEST_OFF_GENERATION + 8]
                .copy_from_slice(&u64::MAX.to_le_bytes());
            hba.seed(1 + slot * 8, &sector);
            winner_lba = Some(1 + slot * 8);
        }
    }
    assert!(winner_lba.is_some(), "no generation-2 copy found on the disk");

    // The corrupt copy is invisible: the key reads as absent (the older
    // generation-1 copy was already retired when the generation-2 save
    // committed), rather than surfacing a permanent checksum error.
    let v = unsafe { save_format::load(&hba, "k") }.unwrap();
    assert!(v.is_none(), "corrupt winner must read as absent, got {v:?}");

    // The documented repair route works: overwrite the damaged key.
    unsafe { save_format::save(&hba, "k", &Value::Int(3)) }.unwrap();
    let v = unsafe { save_format::load(&hba, "k") }.unwrap();
    assert!(matches!(v, Some(Value::Int(3))), "repair failed, got {v:?}");
}

/// A key whose winner is corrupt can still be deleted. Before the fix, the
/// reclamation of the corrupt winner's stale siblings aborted the whole
/// operation (the delete path passed no explicit replacement), so the
/// documented recovery story -- overwrite-then-delete -- was the only way
/// out, and a plain `delete` of a damaged key failed with a checksum error.
#[test]
fn a_corrupt_winner_does_not_block_deleting_its_key() {
    let hba = Hba::new(2048);
    unsafe { save_format::provision(&hba, hba.total_sectors()) }.unwrap();
    unsafe { save_format::save(&hba, "k", &Value::Int(1)) }.unwrap();
    unsafe { save_format::save(&hba, "k", &Value::Int(2)) }.unwrap();

    // Flip a value byte in the generation-2 winner: checksum mismatch, the
    // generation-1 stale sibling still present.
    let mut winner_lba = None;
    for slot in 0..2u64 {
        let mut sector = [0u8; 512];
        unsafe { hba.read_sector(1 + slot * 8, &mut sector) }.unwrap();
        let generation = u64::from_le_bytes(
            sector[TEST_OFF_GENERATION..TEST_OFF_GENERATION + 8].try_into().unwrap(),
        );
        if generation == 2 {
            sector[TEST_OFF_GENERATION + 8] ^= 0xff;
            hba.seed(1 + slot * 8, &sector);
            winner_lba = Some(1 + slot * 8);
        }
    }
    assert!(winner_lba.is_some(), "no generation-2 copy found on the disk");

    let deleted = unsafe { save_format::delete(&hba, "k") }.unwrap();
    assert!(deleted, "delete reported nothing to delete");
    let v = unsafe { save_format::load(&hba, "k") }.unwrap();
    assert!(v.is_none(), "key still readable after delete: {v:?}");

    // The freed slots are reusable: a fresh save succeeds.
    unsafe { save_format::save(&hba, "k", &Value::Int(9)) }.unwrap();
    let v = unsafe { save_format::load(&hba, "k") }.unwrap();
    assert!(matches!(v, Some(Value::Int(9))), "save after delete failed: {v:?}");
}
