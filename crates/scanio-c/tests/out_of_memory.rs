//! Every large allocation is refused once, in every operation. The operation
//! must fail with `OutOfMemory`, not end the process, and work again after that.
//!
//! It is about `scanio-core`, but an allocator takes `unsafe`, which that crate
//! forbids.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};

use scanio_core::*;

/// Allocations of this size depend on the data here: every field is longer.
const LARGE: usize = 4096;

/// How many more large allocations are allowed.
static LEFT: AtomicIsize = AtomicIsize::new(isize::MAX);

struct Refusing;

fn refuse(size: usize) -> bool {
    // Below zero everything large fails.
    size >= LARGE && LEFT.fetch_sub(1, Ordering::SeqCst) <= 0
}

unsafe impl GlobalAlloc for Refusing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if refuse(layout.size()) { std::ptr::null_mut() } else { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        System.dealloc(p, layout)
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if size > layout.size() && refuse(size) { std::ptr::null_mut() } else { System.realloc(p, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Refusing = Refusing;

/// The result as text. That needs memory too, which is not what is tested.
fn show(v: impl std::fmt::Debug) -> String {
    LEFT.store(isize::MAX, Ordering::SeqCst);
    format!("{v:?}")
}

type Operation = Box<dyn Fn() -> Result<String>>;

/// Refuses the first large allocation, then the second, until `f` needs no more.
fn check(name: &str, f: Operation) {
    let want = f().unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut failures = 0;
    for allowed in 0.. {
        LEFT.store(allowed, Ordering::SeqCst);
        let got = f();
        LEFT.store(isize::MAX, Ordering::SeqCst);
        match got {
            Err(Error::OutOfMemory) => failures += 1,
            Err(e) => panic!("{name}: {e} after {allowed} allocations"),
            Ok(got) => {
                assert!(got == want, "{name}: another result after {allowed} allocations");
                break;
            }
        }
    }
    assert!(failures > 0, "{name} has no large allocation");
}

fn files() -> Vec<PathBuf> {
    let dir = std::env::temp_dir().join(format!("scanio_out_of_memory_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mut csv, mut lines) = (String::from("id,n,text\n"), String::new());
    for i in 0..60 {
        // Some with quotes or escapes, so that they need a copy.
        let text = format!("{}{}", if i % 3 == 0 { "\"\"" } else { "" }, "x".repeat(LARGE + i));
        csv += &format!("{}{i},{},\"{text}\"\n", "k".repeat(LARGE), i * 7 % 60);
        let text = text.replace("\"\"", "\\\"");
        lines += &format!("{{\"id\":\"{}{i}\",\"n\":{},\"text\":\"{text}\"}}\n", "k".repeat(LARGE), i * 7 % 60);
    }
    let array = format!("[{}]", lines.trim_end().replace('\n', ","));
    [("a.csv", csv), ("a.ndjson", lines), ("a.json", array)]
        .into_iter()
        .map(|(name, text)| {
            std::fs::write(dir.join(name), text).unwrap();
            dir.join(name)
        })
        .collect()
}

#[test]
fn every_operation_reports_it() {
    // One test, because the allocator is shared by all threads.
    let schema = br#"{"n":{"type":"integer","max":50},"id":{"max_len":4097}}"#; // some rows are valid
    let files = files();
    for path in &files {
        for threads in [1, 3] {
            let run = |name: &str, f: fn(&PathBuf, usize) -> Result<String>| {
                let p = path.clone();
                check(&format!("{name} {} {threads}", path.display()), Box::new(move || f(&p, threads)));
            };
            run("count_where", |p, t| {
                let predicates = vec![Predicate::new(1, Op::Gt, "5")];
                parallel::count_rows_where(p, &QueryOptions { predicates, ..Default::default() }, t).map(show)
            });
            run("columns", |p, t| {
                parallel::scan_columns(p, &QueryOptions::default(), t).map(|c| show(c.columns))
            });
            run("group_by", |p, t| {
                parallel::group_by(p, &QueryOptions::default(), 0, 1, t).map(|g| show(g.entries()))
            });
            run("aggregate", |p, t| parallel::aggregate(p, &QueryOptions::default(), 1, t).map(show));
            run("top_k", |p, t| parallel::top_k(p, &QueryOptions::default(), 1, 9, true, t).map(show));
            run("order_by", |p, t| parallel::order_by(p, &QueryOptions::default(), 2, false, t).map(show));
        }
        let run = |name: &str, f: fn(&PathBuf) -> Result<String>| {
            let p = path.clone();
            check(&format!("{name} {}", path.display()), Box::new(move || f(&p)));
        };
        run("rows as JSON", |p| {
            let mut q = Query::open(p, QueryOptions::default())?;
            let mut n = 0;
            while let Some(b) = read_rows(&mut q, BatchOptions { max_rows: 7, ..Default::default() })? {
                n += b.len();
            }
            Ok(n.to_string())
        });
        run("sequential", |p| {
            let open = || Query::open(p, QueryOptions { chunk_size: Some(5000), ..Default::default() });
            let groups = group_by(&mut open()?, 0, 1)?;
            Ok(show((groups.entries(), top_k(&mut open()?, 1, 9, true)?, order_by(&mut open()?, 2, true)?)))
        });
    }
    for path in &files {
        for threads in [1, 3] {
            let p = path.clone();
            check("report", Box::new(move || {
                let mut out = Vec::new();
                Validator::open(&p, schema)?.with_threads(threads).report(50)?.write_json(&mut out)?;
                Ok(out.len().to_string())
            }));
            let p = path.clone();
            check("outcome", Box::new(move || {
                let mut out = Vec::new();
                Validator::open(&p, schema)?.with_threads(threads).write_outcome(&mut out, true)?;
                Ok(out.len().to_string())
            }));
            let p = path.clone();
            check("files", Box::new(move || {
                let (good, bad) = (p.with_extension("good"), p.with_extension("bad"));
                let mut v = Validator::open(&p, schema)?.with_threads(threads);
                let stats = write_to_files(&mut v, &good, &bad);
                LEFT.store(isize::MAX, Ordering::SeqCst);
                // Neither is left behind after an error.
                let left = [good, bad].map(|f| std::fs::remove_file(f).is_ok());
                assert_eq!(left, [stats.is_ok(); 2]);
                stats.map(show)
            }));
        }
        let p = path.clone();
        check("checked rows as JSON", Box::new(move || {
            let mut v = Validator::open(&p, schema)?;
            let mut n = 0;
            while let Some(b) = read_validated_rows(&mut v, BatchOptions { max_rows: 7, ..Default::default() })? {
                n += b.len();
            }
            Ok(n.to_string())
        }));
    }
    std::fs::remove_dir_all(files[0].parent().unwrap()).unwrap();
}
