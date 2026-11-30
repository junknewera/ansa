"""Compare file tools and rg/sed via the same Carbon PTY and synthetic SIWC provider."""
import argparse
from contextlib import contextmanager
import hashlib
from datetime import datetime, timezone
from importlib.metadata import version
import json
import os
import platform
from pathlib import Path
import re
import shlex
import shutil
import statistics
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from carbon_workspace_pty import Pty, Terminal, completed, local, ready, records, roots, seed_siwc, until

MARKER = "# audit-anchor"
PROMPT = ("Find every '# audit-anchor' in src. After its following 'handler = NAME' line, "
          "insert 'audit = NAME'. Preserve everything else.")
DONE = "Finished inserting the audit lines."
VOCAB_URL = "https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken"
VOCAB_HASH = "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d"


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def offline_encoder(vocab, cache):
    if vocab is None:
        return None
    import tiktoken
    data = vocab.read_bytes()
    if hashlib.sha256(data).hexdigest() != VOCAB_HASH:
        raise ValueError("incorrect o200k_base vocabulary SHA-256")
    # Prepopulate tiktoken's verified cache so loading the encoding stays offline.
    (cache / hashlib.sha1(VOCAB_URL.encode()).hexdigest()).write_bytes(data)
    os.environ["TIKTOKEN_CACHE_DIR"] = str(cache)
    return tiktoken.get_encoding("o200k_base")


def fixture(cwd, size, count):
    directory = cwd / "src"
    directory.mkdir()
    path = directory / "routes.conf"
    total = {"small": 48, "large": 2500}[size]
    positions = {total * (index + 1) // (count + 1): name
                 for index, name in enumerate(["moss", "cobalt", "ochre"][:count])}
    source, expected = [], []
    for index in range(total):
        part = f"# row {index:04} with unchanged configuration\n"
        suffix = ""
        if index in positions:
            name = positions[index]
            part += f"{MARKER}\nhandler = {name}\n"
            suffix = f"audit = {name}\n"
        source.append(part)
        expected.extend((part, suffix))
    path.write_text("".join(source))
    decoy = directory / "other.conf"
    decoy.write_text("handler = untouched\n")
    return {path: "".join(expected).encode(), decoy: decoy.read_bytes()}


def edits_from_context(contexts):
    edits = []
    for context in contexts:
        # Use the neighbouring line delivered by the tool. Neither strategy gets
        # the marker positions or handler names from the fixture generator.
        match = re.search(r"^# audit-anchor\n(handler = ([a-z]+))$", context, flags=re.MULTILINE)
        if not match:
            raise ValueError(f"missing marker or handler in context {context!r}")
        line, name = match.groups()
        edits.append({"old_text": line + "\n", "new_text": line + "\naudit = " + name + "\n"})
    return edits


def native_steps(strategy, token):
    args = {"path": "src", "query": MARKER, "mode": "content", "cursor": "",
            "max_results": 50, "instruction_token": token}
    search, = yield [("search_files", args)]
    hits = search["matches"]
    if not hits or search["next_cursor"] is not None or len({hit["path"] for hit in hits}) != 1:
        raise ValueError(f"unexpected search page {search}")
    target = {"path": hits[0]["path"], "instruction_token": token}
    if strategy == "legacy":
        reads = yield [("read_file", target | {"offset": hit["offset"], "max_bytes": 96}) for hit in hits]
        contexts = [read["content"] for read in reads]
    else:
        contexts = [hit["context"] for hit in hits]
    edits = edits_from_context(contexts)
    if strategy == "context" and len(edits) > 1:
        changes = yield [("edit_file_batch", target | {"edits": edits})]
    else:
        # File reads and independent edit calls each fit one provider response.
        changes = yield [("edit_file", target | edit) for edit in edits]
    if not all(change["applied"] is True for change in changes):
        raise ValueError(f"unsuccessful edits {changes}")


def shell_steps():
    search, = yield [("terminal_exec", {"command": f"rg --with-filename -n -A1 --no-heading --color never -F -- '{MARKER}' src"})]
    if search.get("exit_code") != 0 or not isinstance(search.get("output"), str):
        raise ValueError(f"missing completed terminal_exec result {search}")
    paths = set()
    clauses, checks = [], []
    for hit in search["output"].strip().split("\n--\n"):
        first, second = hit.splitlines()
        file, _, marker = first.rsplit(":", 2)
        if marker != MARKER:
            raise ValueError(f"unexpected rg match {first!r}")
        following = re.fullmatch(re.escape(file) + r"-\d+-(handler = [a-z]+)", second)
        if not following:
            raise ValueError(f"unexpected rg context {second!r}")
        paths.add(file)
        line = following[1]
        name = line.removeprefix("handler = ")
        target = shlex.quote(file)
        checks.append(f'test "$(rg -Fxc -- {shlex.quote(line)} {target})" = 1')
        clauses.append("-e " + shlex.quote(f"/^{line}$/a audit = {name}"))
    if len(paths) != 1:
        raise ValueError(f"unexpected search paths {paths}")
    command = " && ".join([*checks, f"sed -i {' '.join(clauses)} -- {shlex.quote(paths.pop())}"])
    changed, = yield [("terminal_exec", {"command": command})]
    if changed.get("exit_code") != 0:
        raise ValueError(f"unconfirmed shell edit {changed}")


def serve(directory, screen, strategy, steps_for=native_steps):
    """Drive tool choices strictly from the request's own tool results."""
    captures, calls = [], []
    steps = None
    pending = []
    while True:
        deadline = time.monotonic() + 15
        index = len(captures)
        published = directory / f"request-{index}.json"
        while not published.exists():
            screen.drain(.002)
            if screen.child.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError(f"provider request timed out: {screen.raw[-2000:]!r}")
        request = json.loads(published.read_bytes())
        if steps is None:
            token = re.search(r"instruction_token is ([a-f0-9]{64})\.", request["instructions"])[1]
            steps = shell_steps() if strategy == "shell" else steps_for(strategy, token)
            results = None
        else:
            outputs = {entry["call_id"]: json.loads(entry["output"])
                       for entry in request["input"] if entry.get("type") == "function_call_output"}
            results = [outputs[call_id] for call_id in pending]
            for result in results:
                if "error" in result or result.get("exit_code", 0) != 0:
                    raise ValueError(f"{strategy} tool failed: {result}")
        try:
            batch = steps.send(results)
        except StopIteration:
            batch = []
        pending, items = [], []
        for name, arguments in batch:
            call_id = f"call-{len(calls)}"
            calls.append(name)
            pending.append(call_id)
            items.append({"type": "function_call", "id": "item-" + call_id, "call_id": call_id,
                          "namespace": "omh", "name": name, "arguments": compact(arguments),
                          "status": "completed"})
        if not batch:
            items.append({"type": "message", "id": "final", "role": "assistant", "status": "completed",
                          "content": [{"type": "output_text", "text": DONE}]})
        reply = directory / f"reply-{index}.tmp"
        reply.write_text(compact(items))
        reply.rename(reply.with_suffix(".json"))
        captures.append((request, items))
        if not batch:
            return captures, calls


@contextmanager
def carbon_fixture():
    with tempfile.TemporaryDirectory(prefix="ansa-m4-", dir="/tmp") as tmp:
        root = Path(tmp)
        home, cwd = roots(root)
        home.chmod(0o700)
        cwd.chmod(0o700)
        seed_siwc(home)
        yield root, home, cwd


def run_session(adapter, root, home, cwd, prompt, strategy, steps_for=native_steps):
    env = {"HOME": str(home), "XDG_STATE_HOME": str(root / "xdg"), "PATH": os.environ["PATH"],
           "TERM": "xterm", "LC_ALL": "C", "NO_COLOR": "1", "ANSA_NO_ANIMATION": "1"}
    provider = root / "file-benchmark"
    provider.mkdir()
    screen = Pty(str(adapter), root, home, cwd, "", size=(100, 30), base_env=env,
                 argv=["--frontend-fixture", str(root), "siwc-carbon"])
    screen.vt = Terminal(100, 30)
    try:
        # Cold VM startup precedes the measured interval.
        until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "Work session ready", timeout=25)
        start = time.perf_counter()
        screen.send(prompt + "\r")
        captures, calls = serve(provider, screen, strategy, steps_for)
        until(screen, lambda frame: DONE in frame and "Ctrl+C stop" not in screen.vt.line(-2),
              "final answer in chat")
        duration = time.perf_counter() - start
        local(screen, "/exit")
        exit_status = screen.finish()
        if exit_status["exit"] or not exit_status["termios_restored"]:
            raise RuntimeError("Carbon failed to exit cleanly")
    finally:
        screen.close()
    if not completed(root, prompt):
        raise ValueError("missing completed journal turn")
    journal = records(root)
    intents = [row["invocation"]["name"] for row in journal if row["kind"] == "intent"]
    if intents != calls or sum(row["kind"] == "response" for row in journal) != len(captures):
        raise ValueError("durable calls or response count do not match provider exchanges")
    return captures, calls, duration


def trial(adapter, size, count, strategy, encoder):
    with carbon_fixture() as (root, home, cwd):
        expected = fixture(cwd, size, count)
        captures, calls, duration = run_session(adapter, root, home, cwd, PROMPT, strategy)
        observed = {path: path.read_bytes() for path in cwd.rglob("*") if path.is_file()}
        if observed != expected:
            raise ValueError("edited workspace failed the byte-for-byte oracle")
        tokens = ({"input_tokens": sum(len(encoder.encode_ordinary(compact(request))) for request, _ in captures),
                   "output_tokens": sum(len(encoder.encode_ordinary(compact(items))) for _, items in captures)}
                  if encoder is not None else {})
        return {"size": size, "insertions": count, "strategy": strategy, "model_rounds": len(captures),
                "tools": calls, **tokens, "seconds": round(duration, 4),
                "sha256": hashlib.sha256(observed[cwd / "src/routes.conf"]).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", type=Path, required=True, help="frontend-test-adapter executable")
    parser.add_argument("--baseline-adapter", type=Path, help="optional earlier build with the fixture hook")
    parser.add_argument("--vocab", type=Path, help="local o200k_base.tiktoken, required for token measurements")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--strategies", nargs="+", choices=["legacy", "context", "shell"],
                        default=["legacy", "context", "shell"])
    parser.add_argument("--output", type=Path, help="write all observations to a new JSON file")
    args = parser.parse_args()
    if args.repeat < 1 or len(set(args.strategies)) != len(args.strategies):
        parser.error("use a positive repeat and distinct strategies")
    if not shutil.which("rg") or not shutil.which("sed"):
        parser.error("rg and GNU sed must be available in PATH")
    adapter = args.adapter.resolve(strict=True)
    baseline = args.baseline_adapter.resolve(strict=True) if args.baseline_adapter else adapter
    started = datetime.now(timezone.utc)
    rows = []
    with tempfile.TemporaryDirectory() as cache:
        encoder = offline_encoder(args.vocab, Path(cache))
        for repeat in range(args.repeat):
            offset = repeat % len(args.strategies)
            for size in ["small", "large"]:
                for count in [1, 3]:
                    for strategy in args.strategies[offset:] + args.strategies[:offset]:
                        row = trial(baseline if strategy == "legacy" else adapter, size, count, strategy, encoder)
                        rows.append(row)
                        print(f"{size}/{count} {strategy} {row['seconds']} s", file=sys.stderr, flush=True)
    medians = []
    for size, count, strategy in dict.fromkeys((r["size"], r["insertions"], r["strategy"]) for r in rows):
        group = [r for r in rows if (r["size"], r["insertions"], r["strategy"]) == (size, count, strategy)]
        exemplar = group[0]
        for r in group:
            if (r["tools"], r["model_rounds"], r["sha256"]) != (exemplar["tools"], exemplar["model_rounds"], exemplar["sha256"]):
                raise ValueError("repeats performed different work")
        metrics = {key: statistics.median(r[key] for r in group) for key in
                   ["seconds", "input_tokens", "output_tokens"] if key in exemplar}
        medians.append({**exemplar, **metrics})
    executables = {}
    for binary in {adapter, baseline}:
        with binary.open("rb") as source:
            executables[str(binary)] = hashlib.file_digest(source, "sha256").hexdigest()
    report = {"provider": "offline scripted SIWC", "tokenizer": "o200k_base" if encoder else None,
              "tiktoken": version("tiktoken") if encoder else None, "platform": platform.platform(),
              "started_utc": started.isoformat(), "ended_utc": datetime.now(timezone.utc).isoformat(),
              "binary_sha256": executables, "median": medians, "trials": rows}
    if args.output:
        with args.output.open("x") as out:
            json.dump(report, out, indent=2)
            out.write("\n")
    print(json.dumps(medians, indent=2))


if __name__ == "__main__":
    main()
