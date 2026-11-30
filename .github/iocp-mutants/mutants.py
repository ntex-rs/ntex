"""Mutation checks for the IOCP close path, run by .github/workflows/iocp-mutants.yml.

    python mutants.py baseline     run every expected test unmutated, 3 times; all must pass
    python mutants.py <id>         apply mutant <id>, build the ntex-net tests and run each
                                   test expected to catch it; all of them must fail
    python mutants.py apply <id>   only apply mutant <id> to the working tree
    python mutants.py list         list the mutants

A mutant replaces one line fragment that occurs exactly once in its file. The
replacement works on bytes, so CRLF checkouts are not affected. The workspace
denies warnings, so a mutant keeps every field it disables read (`x && false`).
"""

import difflib
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
STREAM = "ntex-net/src/iocp/stream.rs"
OPS = "ntex-net/src/iocp/ops.rs"
REACTOR = "ntex-net/src/iocp/reactor.rs"

# id: (file, original, replacement, tests expected to fail, what the mutant breaks)
MUTANTS = {
    "m1-eof-drain": (
        STREAM,
        "if !st.eof {",
        "if true {",
        ["stream::tests::close_after_eof_skips_drain"],
        "option 1: a close after eof drains the receive queue again",
    ),
    "m1-reset": (
        STREAM,
        "let shutdown = if st.reset {",
        "let shutdown = if st.reset && false {",
        ["stream::tests::close_after_reset_skips_drain_and_shutdown"],
        "option 1: a close after a reset shuts the connection down again",
    ),
    "m1-ended-by": (
        OPS,
        "Flags::EOF | Flags::RESET",
        "Flags::empty()",
        ["stream::tests::close_after_reset_skips_drain_and_shutdown"],
        "option 1: a failed read no longer records the reset",
    ),
    "m1-eof-flag": (
        OPS,
        "ended = Flags::EOF;",
        "ended = Flags::empty();",
        ["stream::tests::close_after_eof_skips_drain"],
        "option 1: a read that returned eof no longer records it",
    ),
    "m1-prepared-eof": (
        STREAM,
        "if st.eof && st.prepared {",
        "if st.eof && st.prepared && false {",
        ["stream::tests::prepared_close_after_eof_skips_shutdown"],
        "option 1: a prepared stream is shut down after eof again",
    ),
    "m2-fionbio": (
        STREAM,
        "let drain = if st.nonblocking {",
        "let drain = if false {",
        ["stream::tests::graceful_close_keeps_socket_mode"],
        "option 2: the drain switches a non-blocking socket to non-blocking mode again",
    ),
    "m3-addr": (
        REACTOR,
        "Some(addr) => addr,",
        "Some(_) => stream.peer_addr()?,",
        ["reactor::tests::prepared_stream_reports_given_peer_address"],
        "option 3: the accept address is ignored, getpeername is called instead",
    ),
    "m5-cancel": (
        STREAM,
        "let rd = if self.ops.read().is_eof() {",
        "let rd = if true {",
        [
            "stream::tests::shutdown_leaves_pending_recv_to_close",
            "stream::tests::shutdown_cancels_pending_send_and_leaves_recv",
        ],
        "option 5: a close cancels the recv in flight again",
    ),
    "m5-handler": (
        STREAM,
        "&& item.close_ops()",
        "&& item.pause_ops()",
        ["stream::tests::shutdown_cancels_pending_send_and_leaves_recv"],
        "option 5: the send completion of a pending close cancels the recv again",
    ),
    "m5-no-shutdown": (
        STREAM,
        "if st.eof && st.prepared {",
        "if st.eof && st.prepared || true {",
        ["stream::tests::shutdown_leaves_pending_recv_to_close"],
        "option 5 premise: closing with a recv in flight and no shutdown resets the connection",
    ),
}

NEXTEST = ["cargo", "nextest", "run", "-p", "ntex-net", "--lib"]


def apply(mutant_id):
    file, old, new, _, about = MUTANTS[mutant_id]
    path = ROOT / file
    src = path.read_bytes()
    count = src.count(old.encode())
    if count != 1:
        sys.exit(f"{mutant_id}: `{old}` occurs {count} times in {file}, expected once")
    dst = src.replace(old.encode(), new.encode())
    path.write_bytes(dst)
    print(f"{mutant_id}: {about}")
    diff = difflib.unified_diff(
        src.decode().splitlines(),
        dst.decode().splitlines(),
        f"a/{file}",
        f"b/{file}",
        n=2,
        lineterm="",
    )
    print("\n".join(diff), flush=True)


def run_test(name):
    """Runs one test, returns the nextest exit code: 0 passed, 100 failed."""
    cmd = NEXTEST + ["--no-tests=fail", "--retries", "0", "-E", f"test(=iocp::{name})"]
    print(f"\n$ {' '.join(cmd)}", flush=True)
    return subprocess.run(cmd, cwd=ROOT, check=False).returncode


def build():
    if subprocess.run(NEXTEST + ["--no-run"], cwd=ROOT, check=False).returncode != 0:
        sys.exit("BUILD FAILED")


def baseline():
    build()
    tests = sorted({t for m in MUTANTS.values() for t in m[3]})
    failed = []
    for round_ in range(3):
        for name in tests:
            if run_test(name) != 0:
                failed.append(f"round {round_ + 1}: {name}")
    print()
    for name in tests:
        print(f"expected test: {name}")
    if failed:
        sys.exit("BASELINE FAILED:\n  " + "\n  ".join(failed))
    print(f"BASELINE OK: {len(tests)} tests passed 3 times")


def run(mutant_id):
    apply(mutant_id)
    build()
    results = {name: run_test(name) for name in MUTANTS[mutant_id][3]}
    print()
    for name, code in results.items():
        state = {0: "SURVIVED (test passed)", 100: "CAUGHT (test failed)"}.get(
            code, f"ERROR (nextest exit {code})"
        )
        print(f"{mutant_id}: {name}: {state}")
    if any(code != 100 for code in results.values()):
        sys.exit(f"{mutant_id}: NOT CAUGHT by every expected test")
    print(f"{mutant_id}: CAUGHT")


def main(args):
    if args == ["list"]:
        for mutant_id, (_, _, _, tests, about) in MUTANTS.items():
            print(f"{mutant_id}: {about} -> {', '.join(tests)}")
    elif args == ["baseline"]:
        baseline()
    elif len(args) == 2 and args[0] == "apply" and args[1] in MUTANTS:
        apply(args[1])
    elif len(args) == 1 and args[0] in MUTANTS:
        run(args[0])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    # piped stdout defaults to cp1252 on Windows, the diff prints source lines
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    main(sys.argv[1:])
