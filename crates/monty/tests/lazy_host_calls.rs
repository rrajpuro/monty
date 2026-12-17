//! Opt-in deferred dispatch of async host functions.

use monty::{Dump, MontyRepl, ReplProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, PrintWriter, ResourceTracker,
};

fn repl(lazy: bool) -> MontyRepl {
    let mut session = MontyRepl::new("lazy.py", ResourceTracker::default(), CompileOptions::default());
    if lazy {
        session.set_lazy_async_calls(Some(vec!["read_a".into(), "write_b".into(), "mcp".into()]));
    }
    session
}

fn run(session: MontyRepl, code: &str) -> ReplProgress {
    session.feed_start(code, vec![], PrintWriter::Disabled).unwrap()
}

fn round_trip(p: ReplProgress) -> ReplProgress {
    let bytes = dump("lazy.py", None, &[], SessionRef::Suspended(&p)).unwrap();
    drop(p.into_repl());
    let Session::Suspended(state) = Dump::load(&bytes).unwrap().state else {
        panic!("expected the same session state after reload")
    };
    *state
}

fn expect_pending(p: ReplProgress, name: &str) -> ReplProgress {
    let f = p.into_function_call().expect("function call");
    assert_eq!(f.function_name, name);
    assert!(f.is_async);
    f.resume_pending(PrintWriter::Disabled).unwrap()
}

fn resolve(p: ReplProgress) -> ReplProgress {
    let f = p.into_resolve_futures().expect("blocked");
    let results = f
        .pending_call_ids()
        .iter()
        .map(|i| (*i, ExtFunctionResult::Return(MontyObject::int(42))))
        .collect();
    f.resume(results, PrintWriter::Disabled).unwrap()
}

#[test]
fn only_awaited_calls_reach_the_host_in_lazy_mode() {
    let code = "b = write_b(value=1)\nawait read_a()";
    let eager = run(repl(false), code).into_function_call().unwrap();
    assert_eq!(eager.function_name, "write_b");
    drop(eager.into_repl());
    let p = expect_pending(run(repl(true), code), "read_a");
    assert_eq!(resolve(p).into_complete().unwrap().1, MontyObject::int(42));
}

#[test]
fn sequential_awaits_survive_restore_at_every_suspension() {
    let p = run(
        repl(true),
        "a = read_a()\nb = write_b()\nx = await a\ny = await b\nx + y",
    );
    let p = expect_pending(round_trip(p), "read_a");
    let p = resolve(round_trip(p));
    let p = expect_pending(round_trip(p), "write_b");
    assert_eq!(resolve(round_trip(p)).into_complete().unwrap().1, MontyObject::int(84));
}

#[test]
fn gathered_calls_can_resume_out_of_order_across_dumps() {
    let p = run(
        repl(true),
        "import asyncio\na = read_a()\nb = write_b()\nawait asyncio.gather(a, b)",
    );
    let p = expect_pending(round_trip(p), "read_a");
    let p = expect_pending(round_trip(p), "write_b");
    let f = round_trip(p).into_resolve_futures().unwrap();
    let mut ids = f.pending_call_ids().to_vec();
    assert_eq!(ids.len(), 2);
    ids.sort_unstable();
    let p = f
        .resume(
            vec![(ids[1], ExtFunctionResult::Return(MontyObject::int(2)))],
            PrintWriter::Disabled,
        )
        .unwrap();
    let f = round_trip(p).into_resolve_futures().unwrap();
    assert_eq!(f.pending_call_ids(), &[ids[0]]);
    let p = f
        .resume(
            vec![(ids[0], ExtFunctionResult::Return(MontyObject::int(1)))],
            PrintWriter::Disabled,
        )
        .unwrap();
    assert_eq!(
        p.into_complete().unwrap().1,
        MontyObject::list([MontyObject::int(1), MontyObject::int(2)])
    );
}

#[test]
fn mutation_before_dispatch_is_visible_to_the_host() {
    let call = run(repl(true), "x = [1]\nb = mcp('write-b', fn=x)\nx.append(2)\nawait b")
        .into_function_call()
        .unwrap();
    assert_eq!(
        call.args.kwarg("fn").unwrap().to_owned(),
        MontyObject::list([MontyObject::int(1), MontyObject::int(2)])
    );
    assert!(call.allow_eager_await);
    let p = call
        .resume_eager(Ok(MontyObject::int(17)), PrintWriter::Disabled)
        .unwrap();
    assert_eq!(p.into_complete().unwrap().1, MontyObject::int(17));
}

#[test]
fn create_task_drives_a_lazy_call() {
    let p = run(
        repl(true),
        "import asyncio\nb = asyncio.create_task(write_b())\nawait b",
    );
    let p = expect_pending(p, "write_b");
    assert_eq!(resolve(round_trip(p)).into_complete().unwrap().1, MontyObject::int(42));
}

#[test]
fn awaiting_a_coroutine_twice_raises() {
    let p = run(
        repl(true),
        r"
a = read_a()
x = await a
try:
    await a
except RuntimeError:
    x = 5
x
",
    );
    assert_eq!(
        resolve(expect_pending(p, "read_a")).into_complete().unwrap().1,
        MontyObject::int(5)
    );
}

#[test]
fn pending_host_error_reaches_the_await_site() {
    let p = run(
        repl(true),
        "a = read_a()\ntry:\n    x = await a\nexcept ValueError:\n    x = 5\nx",
    );
    let f = expect_pending(p, "read_a").into_resolve_futures().unwrap();
    let err = MontyException::new(ExcType::ValueError, Some("denied".into()));
    let id = f.pending_call_ids()[0];
    let p = f
        .resume(vec![(id, ExtFunctionResult::Error(err))], PrintWriter::Disabled)
        .unwrap();
    assert_eq!(p.into_complete().unwrap().1, MontyObject::int(5));
}

#[test]
fn typed_alias_needs_no_name_hint() {
    let p = repl(true)
        .feed_start(
            "a = tool\nunused = a()\nb = a(value=4)\nawait b",
            vec![("tool".to_string(), MontyObject::async_function("lookup", None))],
            PrintWriter::Disabled,
        )
        .unwrap();
    let f = p.into_function_call().unwrap();
    assert_eq!(f.function_name, "lookup");
    assert!(f.is_async);
    assert_eq!(f.args.kwarg("value").unwrap().as_int(), Some(4));
    let p = f.resume_pending(PrintWriter::Disabled).unwrap();
    assert_eq!(resolve(p).into_complete().unwrap().1, MontyObject::int(42));
}

#[test]
fn argument_expressions_are_eager() {
    let f = run(repl(true), "b = write_b(value=inline())\n1")
        .into_function_call()
        .unwrap();
    assert_eq!(f.function_name, "inline");
    let p = f.resume(MontyObject::int(11), PrintWriter::Disabled).unwrap();
    assert_eq!(p.into_complete().unwrap().1, MontyObject::int(1));
}

#[test]
fn original_call_site_survives_repl_reload() {
    let code = "prefix='▶'\nb = write_b(device='B')";
    let (r, _) = run(repl(true), code).into_complete().unwrap();
    let bytes = dump("lazy.py", None, &[], SessionRef::Idle(&r)).unwrap();
    let Session::Idle(saved) = Dump::load(&bytes).unwrap().state else {
        panic!("expected the same session state after reload")
    };
    let p = run(*saved, "import asyncio\nawait asyncio.gather(b, read_a())");
    let f = round_trip(p).into_function_call().unwrap();
    assert_eq!(f.function_name, "write_b");
    assert_eq!(f.position.filename, "<python-input-0>");
    assert_eq!(
        &code[f.position.start as usize..f.position.end as usize],
        "write_b(device='B')"
    );
    let next = f
        .resume_pending(PrintWriter::Disabled)
        .unwrap()
        .into_function_call()
        .unwrap();
    assert_eq!(next.position.filename, "<python-input-1>");
    let p = next.resume_pending(PrintWriter::Disabled).unwrap();
    assert!(resolve(p).into_complete().is_some());
}

#[test]
fn unused_calls_do_not_allocate_ids() {
    let first = run(repl(true), "await read_a()").into_function_call().unwrap();
    let other = run(repl(true), "b = write_b()\nc = read_a()\nawait read_a()")
        .into_function_call()
        .unwrap();
    assert_eq!(first.call_id, other.call_id);
    drop(first.into_repl());
    drop(other.into_repl());
}

#[test]
fn implicit_run_uses_normal_continuation() {
    let p = run(repl(true), "import asyncio\nasyncio.run(read_a()) + 8");
    let p = expect_pending(round_trip(p), "read_a");
    assert_eq!(resolve(round_trip(p)).into_complete().unwrap().1, MontyObject::int(50));
}

#[test]
fn duplicate_task_creation_does_not_duplicate_writes() {
    let p = run(
        repl(true),
        r"
import asyncio
c = write_b()
t1 = asyncio.create_task(c)
t2 = asyncio.create_task(c)
x = await t1
try:
    await t2
except RuntimeError:
    x += 1
x
",
    );
    let p = expect_pending(round_trip(p), "write_b");
    assert_eq!(resolve(round_trip(p)).into_complete().unwrap().1, MontyObject::int(43));
}

#[test]
fn eager_host_failure_reaches_the_await_site() {
    let p = run(
        repl(true),
        "b = write_b()\ntry:\n    await b\nexcept ValueError:\n    x = 9\nx",
    );
    let f = round_trip(p).into_function_call().unwrap();
    assert!(f.allow_eager_await);
    let err = MontyException::new(ExcType::ValueError, Some("denied".into()));
    let p = f.resume_eager(Err(err), PrintWriter::Disabled).unwrap();
    assert_eq!(p.into_complete().unwrap().1, MontyObject::int(9));
}

#[test]
fn keyword_unpacking_and_mutation() {
    let p = run(
        repl(true),
        r"
k = 'new' + str(3)
x = [1]
d = {k: x}
b = write_b(1, 2, 3, **d)
d[k] = False
x.append(4)
await b
",
    );
    let f = round_trip(p).into_function_call().unwrap();
    assert_eq!(f.args.arg(2).unwrap().as_int(), Some(3));
    assert_eq!(
        f.args.kwarg("new3").unwrap().to_owned(),
        MontyObject::list([MontyObject::int(1), MontyObject::int(4)])
    );
    let p = f.resume_pending(PrintWriter::Disabled).unwrap();
    assert!(resolve(p).into_complete().is_some());
}

#[test]
fn dropped_cyclic_argument_survives_collection() {
    let p = run(
        repl(true),
        r"
for i in range(3000):
    x = []
    x.append(write_b(x=x))
del x
await read_a()
",
    );
    assert!(
        resolve(expect_pending(round_trip(p), "read_a"))
            .into_complete()
            .is_some()
    );
}

#[test]
fn parallel_host_failure_after_restore() {
    let p = run(
        repl(true),
        r"
import asyncio
x = 0
try:
    await asyncio.gather(read_a(), write_b())
except ValueError:
    x = 3
x
",
    );
    let f = round_trip(expect_pending(expect_pending(p, "read_a"), "write_b"))
        .into_resolve_futures()
        .unwrap();
    let ids = f.pending_call_ids().to_vec();
    let err = MontyException::new(ExcType::ValueError, Some("denied".into()));
    let p = f
        .resume(
            vec![
                (ids[0], ExtFunctionResult::Error(err)),
                (ids[1], ExtFunctionResult::Return(MontyObject::int(9))),
            ],
            PrintWriter::Disabled,
        )
        .unwrap();
    assert_eq!(p.into_complete().unwrap().1, MontyObject::int(3));
}

#[test]
fn gathering_same_coroutine_twice_dispatches_once() {
    let p = run(repl(true), "import asyncio\nb = write_b()\nawait asyncio.gather(b, b)");
    let p = expect_pending(round_trip(p), "write_b");
    assert_eq!(
        resolve(round_trip(p)).into_complete().unwrap().1,
        MontyObject::list([MontyObject::int(42), MontyObject::int(42)])
    );
}

#[test]
fn same_result_for_different_task_waiters() {
    let p = run(
        repl(true),
        r"
import asyncio
t = asyncio.create_task(write_b())
a = await t
b = await t
a + b
",
    );
    let p = expect_pending(round_trip(p), "write_b");
    assert_eq!(resolve(round_trip(p)).into_complete().unwrap().1, MontyObject::int(84));
}

#[test]
fn mixed_python_and_host_coroutines_dispatch_together() {
    let p = run(
        repl(true),
        r"
import asyncio

async def local():
    return await read_a() + 1
await asyncio.gather(local(), write_b())
",
    );
    let p = expect_pending(round_trip(expect_pending(round_trip(p), "read_a")), "write_b");
    assert_eq!(
        resolve(round_trip(p)).into_complete().unwrap().1,
        MontyObject::list([MontyObject::int(43), MontyObject::int(42)])
    );
}

#[test]
fn explicit_sync_value_wins_over_a_bare_name_hint() {
    let p = repl(true)
        .feed_start(
            "pending = deferred()\nvalue = immediate()\nvalue + await pending",
            vec![
                ("immediate".into(), MontyObject::function("write_b", None)),
                ("deferred".into(), MontyObject::async_function("write_b", None)),
            ],
            PrintWriter::Disabled,
        )
        .unwrap();
    let call = p.into_function_call().unwrap();
    assert_eq!(call.function_name, "write_b");
    assert!(!call.is_async);
    let p = call.resume(MontyObject::int(1), PrintWriter::Disabled).unwrap();
    assert_eq!(
        resolve(expect_pending(p, "write_b")).into_complete().unwrap().1,
        MontyObject::int(43)
    );
}
