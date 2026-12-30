//! Whether work is really spread over threads. A fallback to one thread would
//! return the right answer, only slower. The counter is global, so this test
//! has a process to itself.

mod common;

use common::TempFile;
use scanio_core::{parallel, Op, Predicate, QueryOptions};

#[test]
fn large_files_start_threads_and_small_ones_do_not() {
    let predicates = [Predicate::new(0, Op::Gt, "5")];
    let started = |file: &TempFile| {
        let before = parallel::threads_started();
        parallel::count_rows(file, 4).unwrap();
        parallel::count_rows_where(file, &QueryOptions { predicates: predicates.to_vec(), ..Default::default() }, 4).unwrap();
        parallel::group_by(file, &QueryOptions::default(), 0, 0, 4).unwrap();
        parallel::threads_started() - before
    };
    assert_eq!(started(&TempFile::new(".csv", "a\n1\n2\n")), 0);
    assert_eq!(started(&TempFile::new(".csv", &("a\n".to_string() + &"12345\n".repeat(100_000)))), 12);
}
