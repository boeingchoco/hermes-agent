"""The rich-sent index write runs off the event loop for coroutine callers."""

import asyncio
import threading
import time

import pytest

from gateway import rich_sent_store


@pytest.fixture
def isolated_store(tmp_path, monkeypatch):
    monkeypatch.setattr(rich_sent_store, "_store_path", lambda: str(tmp_path / "rich_sent.json"))


def test_record_async_runs_off_the_loop_thread(isolated_store, monkeypatch):
    writer_thread: list[int] = []
    real_update = rich_sent_store._update

    def spy_update(chat_id, message_id, fields):
        writer_thread.append(threading.get_ident())
        real_update(chat_id, message_id, fields)

    monkeypatch.setattr(rich_sent_store, "_update", spy_update)

    async def go():
        await rich_sent_store.record_async("chat", "42", "hello")
        return threading.get_ident()

    loop_thread = asyncio.run(go())
    assert writer_thread and writer_thread[0] != loop_thread
    assert rich_sent_store.lookup("chat", "42") == "hello"


def test_concurrent_record_async_calls_lose_no_entry(isolated_store, monkeypatch):
    """Two off-loop RMWs for different keys must both land in the durable file.

    Slowing the write forces the lost-update race described on
    ``rich_sent_store._LOCK`` unless ``_update`` is serialized.
    """
    real_write = rich_sent_store.atomic_json_write

    def slow_write(path, data, *a, **kw):
        time.sleep(0.2)
        return real_write(path, data, *a, **kw)

    monkeypatch.setattr(rich_sent_store, "atomic_json_write", slow_write)

    async def go():
        await asyncio.gather(
            rich_sent_store.record_async("chat", "1", "one"),
            rich_sent_store.record_async("chat", "2", "two"),
        )

    asyncio.run(go())
    assert rich_sent_store.lookup("chat", "1") == "one"
    assert rich_sent_store.lookup("chat", "2") == "two"


def test_split_delivery_publishes_all_markers_together(isolated_store, monkeypatch):
    """Readers see all landed ids together, including the caption already saved by the adapter."""
    monkeypatch.setattr(rich_sent_store, "_MAX_ENTRIES", 3)
    rich_sent_store.record("chat", "old", "evict me")
    rich_sent_store.record("chat", "2", "caption")
    published = []
    write = rich_sent_store.atomic_json_write

    def observe(path, data, **kwargs):
        write(path, data, **kwargs)
        published.append(set(rich_sent_store.read_json_or_empty(path)))

    monkeypatch.setattr(rich_sent_store, "atomic_json_write", observe)
    rich_sent_store.record_marker("chat", [None], "report", "empty")
    rich_sent_store.record_marker("chat", [1, "2", None, 2, 3], "report", "daily")

    assert published == [{"chat:1", "chat:2", "chat:3"}]
    assert rich_sent_store.lookup("chat", "2") == "caption"
    for message_id in ("1", "2", "3"):
        assert rich_sent_store.lookup_marker("chat", message_id, "report") == "daily"
