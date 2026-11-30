"""Measure the offline SSE reducer and Carbon tool rounds. Print one JSON record per case."""
import argparse
import json
from pathlib import Path
from statistics import median
import subprocess

from file_tools import carbon_fixture, compact, run_session

ROUND_TWO = Path(__file__).resolve().parents[1] / "tests/fixtures/round2.sse"
TEXT = "a" * 512
READ_BYTES = 8192
READ_ROUNDS = 32


def framed_answer(deltas):
    """Reframe one admitted corpus message into equal ASCII deltas."""
    template = ROUND_TWO.read_text().replace("OMH_TOOL_OK:OMH_FIXED_VALUE_42", TEXT)
    events = []
    for line in template.splitlines():
        if line.startswith("data: "):
            event = json.loads(line.removeprefix("data: "))
            if event["type"] == "response.output_text.delta":
                events.extend(event | {"delta": TEXT[:len(TEXT) // deltas]} for _ in range(deltas))
            else:
                events.append(event)
    return "".join("data: " + compact(e | {"sequence_number": i}) + "\n\n"
                   for i, e in enumerate(events)), len(events)


def stream_benchmark(adapter, deltas, preview, samples):
    body, events = framed_answer(deltas)
    command = compact(dict(op="measure_stream", body=body, preview=preview)) + "\n"
    measured = subprocess.run([adapter], input=command * (samples + 1), text=True,
                              stdout=subprocess.PIPE, check=True)
    runs = [json.loads(line) for line in measured.stdout.splitlines()]
    if len(runs) != samples + 1:
        raise ValueError("unexpected number of SSE samples")
    for run in runs:
        item, = run["items"]
        part, = item["content"]
        if (item["type"] != "message" or part.get("text") != TEXT or run["calls"] != 0
                or (run["first_visible_ns"] is not None) != preview):
            raise ValueError("SSE response, preview or tool admission differs from fixture")
    runs = runs[1:]  # One unreported warm-up in the same process.
    return {"case": "stream", "deltas": deltas, "events": events, "preview": preview, "samples": samples,
            "median_wall_ms": median(r["wall_ns"] for r in runs) / 1e6,
            "median_first_visible_ms": median(r["first_visible_ns"] for r in runs) / 1e6 if preview else None,
            "median_cpu_ms_per_1000_events": median(r["cpu_ns"] for r in runs) / 1e6 * 1000 / events}


def tool_steps(case, token):
    if case == "empty_search":
        cursor, seen = "", set()
        while cursor is not None:
            if cursor in seen:
                raise ValueError("search cursor did not advance")
            seen.add(cursor)
            result, = yield [("search_files", dict(path="src", mode="content", query="absent", cursor=cursor,
                                                  max_results=50, instruction_token=token))]
            if result["matches"]:
                raise ValueError("unexpected match in fixture")
            cursor = result["next_cursor"]
    else:
        for i in range(READ_ROUNDS):
            result, = yield [("read_file", dict(path="src/doc", offset=READ_BYTES * i, max_bytes=READ_BYTES,
                                               instruction_token=token))]
            if result["content"] != "A" * READ_BYTES:
                raise ValueError("incorrect file range")


def tool_benchmark(adapter, case):
    with carbon_fixture() as (root, home, cwd):
        source = cwd / "src"
        source.mkdir()
        if case == "empty_search":
            for i in range(4096):
                (source / f"f{i}").write_bytes(b"short input\n")
        else:
            (source / "doc").write_bytes(b"A" * (READ_ROUNDS * READ_BYTES))
        captures, calls, elapsed = run_session(adapter, root, home, cwd, "Exercise offline file tools.",
                                              case, tool_steps)
        return {"case": case, "tool_calls": len(calls), "model_rounds": len(captures), "wall_seconds": elapsed,
                "journal_bytes": sum(p.stat().st_size for p in root.rglob("part-*.log")),
                "request_bytes": sum(len(compact(request).encode()) for request, _ in captures)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--protocol-adapter", type=Path, help="run the SSE reducer matrix")
    parser.add_argument("--frontend-adapter", type=Path, help="run the two Carbon tool scenarios")
    parser.add_argument("--samples", type=int, default=3, help="measured SSE runs per case, after one warm-up")
    args = parser.parse_args()
    if not (args.protocol_adapter or args.frontend_adapter) or not 1 <= args.samples <= 100:
        parser.error("supply at least one adapter and 1–100 SSE samples")
    if args.protocol_adapter:
        adapter = args.protocol_adapter.resolve(strict=True)
        for deltas in (32, 64, 128, 256, 512):
            for preview in (False, True):
                print(compact(stream_benchmark(adapter, deltas, preview, args.samples)), flush=True)
    if args.frontend_adapter:
        adapter = args.frontend_adapter.resolve(strict=True)
        for case in ("read", "empty_search"):
            print(compact(tool_benchmark(adapter, case)), flush=True)


if __name__ == "__main__":
    main()
