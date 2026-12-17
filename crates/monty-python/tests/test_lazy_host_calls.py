"""Exercise opt-in host coroutines through real subprocess workers."""

import asyncio

import pytest
from inline_snapshot import snapshot

from pydantic_monty import (
    AsyncFunctionSnapshot,
    AsyncMonty,
    FunctionSnapshot,
    FutureSnapshot,
    MontyComplete,
    MontySession,
)


def test_only_awaited_call_gets_an_id(session: MontySession):
    code = "a = status('A')\nb = reboot('B')\nawait a"
    call = session.feed_start(code, lazy_async_calls=['status', 'reboot'])
    assert isinstance(call, FunctionSnapshot)
    assert call.function_name == snapshot('status')
    assert call.args == snapshot(('A',))
    waiting = call.resume({'future': ...})
    assert isinstance(waiting, FutureSnapshot)
    assert waiting.pending_call_ids == [call.call_id]
    done = waiting.resume({call.call_id: {'return_value': 'online'}})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot('online')

    # The next feed defaults to immediate dispatch, even for the same name.
    immediate = session.feed_start("reboot('C')\nawait b")
    assert isinstance(immediate, FunctionSnapshot)
    assert immediate.args == snapshot(('C',))
    deferred = immediate.resume({'return_value': None})
    assert isinstance(deferred, FunctionSnapshot)
    assert deferred.args == snapshot(('B',))
    done = deferred.resume({'return_value': 'restarted'})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot('restarted')


def test_declared_names_do_not_shadow_local_functions(session: MontySession):
    done = session.feed_start('def f():\n    return 42\nf()', lazy_async_calls=['f'])
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(42)


def test_invalid_lazy_argument_fails_before_execution(session: MontySession):
    with pytest.raises(TypeError, match='lazy_async_calls'):
        session.feed_start('side_effect()', lazy_async_calls='side_effect')  # type: ignore[arg-type]
    assert session.feed_run('1 + 1') == snapshot(2)


async def test_restore_with_a_dormant_call_and_a_suspended_call():
    seen: list[str] = []

    async def fetch(key: str) -> str:
        seen.append(key)
        return key

    code = "a = fetch('A')\nb = fetch('B')\nawait b + await a"
    lookup = {'fetch': fetch}
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            call = await session.feed_start(code, external_lookup=lookup, lazy_async_calls=True)
            assert isinstance(call, AsyncFunctionSnapshot)
            assert call.args == snapshot(('B',))
            blob = call.dump()
        async with pool.checkout() as session:
            restored = await session.load_snapshot(blob, external_lookup=lookup)
            assert isinstance(restored, AsyncFunctionSnapshot)
            a = await restored.resume_auto()
            assert isinstance(a, AsyncFunctionSnapshot)
            assert a.args == snapshot(('A',))
            done = await a.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot('BA')
    assert seen == snapshot(['B', 'A'])


@pytest.mark.parametrize('stream', [False, True])
async def test_gather_starts_both_callbacks_and_skips_unused_alias(stream: bool):
    ready = asyncio.Event()
    seen: list[int] = []

    async def fetch(key: int) -> int:
        seen.append(key)
        if key == 1:
            await ready.wait()
        elif key == 2:
            ready.set()
        return key

    code = """
import asyncio
alias = fetch
unused = alias(0)
left = fetch(1)
right = alias(2)
await asyncio.gather(left, right)
"""
    async with AsyncMonty(stream_async_calls=stream) as pool:
        async with pool.checkout() as session:
            result = await asyncio.wait_for(
                session.feed_run(code, external_lookup={'fetch': fetch}, lazy_async_calls=True), timeout=5
            )
    assert result == snapshot([1, 2])
    assert sorted(seen) == snapshot([1, 2])


async def test_async_callback_failure_appears_at_await():
    def convert(n: int) -> int:
        return n + 1

    async def fail(n: int) -> None:
        raise ValueError(str(n))

    code = """
pending = fail(convert(2))
try:
    await pending
except ValueError as exc:
    result = str(exc)
result
"""
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            result = await session.feed_run(
                code, external_lookup={'convert': convert, 'fail': fail}, lazy_async_calls=True
            )
    assert result == snapshot('3')


async def test_unused_calls_do_not_consume_suspension_budget():
    seen: list[int] = []

    async def fetch(key: int) -> int:
        seen.append(key)
        return key

    async with AsyncMonty(stream_async_calls=True) as pool:
        async with pool.checkout(limits={'max_suspensions': 1}) as session:
            result = await session.feed_run(
                'calls = [fetch(i) for i in range(20)]\nawait calls[7]',
                external_lookup={'fetch': fetch},
                lazy_async_calls=True,
            )
    assert result == snapshot(7)
    assert seen == snapshot([7])
