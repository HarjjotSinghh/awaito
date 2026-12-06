"""Write the Python-store fixture that engine/tests/store.rs (test_reads_a_python_store) reads.

Run once from the repo root:  python3 -I engine/tests/fixtures/make_python_store.py
It uses core/threads.py unchanged and writes engine/tests/fixtures/python-store/{threads/,expect.json}.
Only /tmp paths end up in the fixture.
"""
import json
import os
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
sys.path.insert(0, os.path.join(REPO, "core"))

import watcher  # noqa: E402

watcher.HOME = tempfile.mkdtemp(prefix="awaito-fixture-home-")  # nothing touches ~/.awaito

import threads  # noqa: E402

OUT = os.path.join(HERE, "python-store")
ROOT = os.path.join(OUT, "threads")
PROJECT = "/tmp/awaito-fixture-project"


def main() -> None:
    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(PROJECT, exist_ok=True)
    store = threads.ThreadStore(ROOT, epoch="py000001")

    # main thread: a rotated log, receipts, one open request, a verified limit, non-ASCII words
    store.rotate_bytes = 400
    rec = store.create("fake", PROJECT, prompt="fixture main thread", model="m1", effort="high")
    tid = rec["id"]
    store.update(tid, status="running")
    for i in range(12):
        store.append(tid, {"kind": "text", "text": f"line {i} café 日本", "extra": {"n": i}})
    for cid in ("cmd-1", "cmd-2", "cmd-3"):
        store.receipt(tid, cid, "send")
    now = watcher.iso(watcher.now())
    req = {"id": "req-fixture-1", "type": "permission", "response_capability": "live", "state": "open",
           "summary": "Bash", "payload": {"tool": "Bash"}, "options": [], "createdAt": now, "expiresAt": now}
    limit = {"scope": "session", "resetAt": "2030-01-01T00:00:00Z", "verified": True, "source": "structured",
             "state": "warning", "info": {"status": "allowed_warning"}, "at": now}
    last_agent = "Fertig: café ✓ 日本語"
    store.update(tid, status="waiting", requests=[req], limit=limit, lastAgent=last_agent)

    # plain thread: ASCII only, a log whose last line was cut by a crash
    plain = store.create("fake", PROJECT, prompt="plain ascii thread")
    pid = plain["id"]
    store.update(pid, status="running")
    for i in range(3):
        store.append(pid, {"kind": "text", "text": f"plain {i}"})
    store.update(pid, status="idle", lastAgent="done", turns=1)
    with open(os.path.join(ROOT, pid + ".jsonl"), "a", encoding="utf-8") as fh:
        fh.write('{"kind": "text", "text": "cut sho')

    # outside thread with an owner lease
    store.upsert_outside("fake", {"session": "ext-fixture", "project_path": PROJECT, "title": "outside one",
                                  "lastUser": "hello", "updatedAt": now, "running": False,
                                  "owner": {"lease_until": "2000-01-01T00:00:00Z"}})

    try:
        os.remove(os.path.join(ROOT, ".lock"))
    except FileNotFoundError:
        pass
    events = len(store.events(tid))
    expect = {"records": len(store.all()), "main": tid, "title": store.get(tid)["title"],
              "last_agent": store.get(tid)["lastAgent"], "receipts": len(store.get(tid)["receipts"]),
              "request": req["id"], "plain": pid, "events": events}
    with open(os.path.join(OUT, "expect.json"), "w", encoding="utf-8") as fh:
        json.dump(expect, fh, indent=2, ensure_ascii=False)
        fh.write("\n")
    shutil.rmtree(watcher.HOME, ignore_errors=True)
    print(f"wrote {OUT}: {expect['records']} records, {events} main events")


if __name__ == "__main__":
    main()
