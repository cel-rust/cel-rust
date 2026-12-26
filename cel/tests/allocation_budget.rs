//! The allocation budget, measured against what is allocated for real: it is no
//! good if an expression can get well past it. There is a single test here, as
//! the heap is that of the whole process.

use cel::extensions::{Lists, Strings, TwoVarComprehensions};
use cel::{Context, Env, ExecutionError, FunctionContext, Program, ResolveResult, RuntimeOptions};
use std::sync::{Arc, Barrier};

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const LIMIT: u64 = 1 << 20;

/// Has 8 threads put together a string of 600 KB each, at once.
fn in_threads(ftx: &FunctionContext) -> ResolveResult {
    let program = Program::compile("size(text.replace('a', 'aaa'))").unwrap();
    let start = Barrier::new(8);
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                start.wait();
                let _ = program.execute(ftx.ptx);
            });
        }
    });
    Ok(true.into())
}

#[test]
fn an_evaluation_stays_close_to_its_allocation_budget() {
    let chain = |init: &str, step: &str| format!("{init}{}", step.repeat(40));
    for src in [
        // Doubling at every step.
        chain("['a']", ".map(s, s + s)"),
        chain("[[1]]", ".map(l, l + l)"),
        chain("[1]", ".map(l, [l, l])"),
        chain("[1]", ".map(l, {1: l, 2: l})"),
        chain("[1]", ".map(l, optional.of([l, l]))"),
        chain("[b'a']", ".map(b, b + b)"),
        chain("{'a': 'a'}", ".transformMap(k, v, v + v)"),
        chain("['a']", ".map(s, [s, s].join(s))"),
        chain("['a']", ".map(s, '%s%s'.format([s, s]))"),
        chain("['a']", ".map(s, '%s'.format([{s: s}]))"),
        // By the product of two lengths, in one call.
        chain("'a'", ".replace('a', 'aaaaaaaaaaaaaaaa')"),
        "big.replace('a', big)".to_owned(),
        "big.replace('', big)".to_owned(),
        "big.split('').join(big)".to_owned(),
        // A little at a time.
        "many.map(x, many.map(y, x))".to_owned(),
        "many.map(x, many.filter(y, x == y))".to_owned(),
        "many.transformMap(i, x, many)".to_owned(),
        "many.map(x, big)".to_owned(),
        // Out of small parts.
        "text.split('')".to_owned(),
        "text.split('', 100000)".to_owned(),
        "text.split('a')".to_owned(),
        "[big, big, big, big].map(x, x.split('')).flatten()".to_owned(),
        // Out of nothing.
        "lists.range(1000000)".to_owned(),
        // Of what is larger than the budget to begin with.
        "size(huge.replace('zz', 'y'))".to_owned(),
        "size(huge.replace('a', 'b'))".to_owned(),
        "size(huge.split('zz'))".to_owned(),
        "size([huge])".to_owned(),
        "huge".to_owned(),
        // Which leaves next to nothing of it, but moves it in a list.
        format!("size([{}])", ["text.replace('a', '')"; 20].join(", ")) + " / size(huge + 'a')",
        // By threads that share the evaluation.
        "in_threads()".to_owned(),
    ] {
        let mut env = Env::stdlib();
        env.add_library(Strings::default()).unwrap();
        env.add_library(Lists::default()).unwrap();
        env.add_library(TwoVarComprehensions::default()).unwrap();
        env.set_options(RuntimeOptions::default().with_max_allocated_bytes(LIMIT));
        let env = Arc::new(env);
        let program = env.compile(&src).unwrap();
        let mut ctx = Context::with_env(env);
        ctx.add_variable_from_value("big", "a".repeat(10_000));
        ctx.add_variable_from_value("text", "a".repeat(200_000));
        ctx.add_function("in_threads", in_threads).unwrap();
        ctx.add_variable_from_value("huge", "a".repeat(8 << 20));
        ctx.add_variable_from_value("many", vec![1; 10_000]);

        // What's allocated from here on: the peak is this evaluation's own.
        let profiler = dhat::Profiler::builder().testing().build();
        let result = program.execute(&ctx);
        let peak = dhat::HeapStats::get().max_bytes as u64;
        drop(profiler);

        assert_eq!(
            result,
            Err(ExecutionError::AllocationBudgetExceeded { limit: LIMIT }),
            "{src}"
        );
        // Twice the budget, as sizes are estimates, and growing a buffer takes
        // having both the old one and the new.
        assert!(peak < 2 * LIMIT, "{peak} bytes for {src}");
    }
}
