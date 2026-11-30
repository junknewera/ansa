"""Exercise bundled skill pages through Carbon, SIWC request replay and session reopen."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile

from carbon_workspace_pty import Pty, Terminal, local, ready, roots, seed_siwc, until


def run(adapter):
    with tempfile.TemporaryDirectory(prefix="ansa-m4-", dir="/tmp") as tmp:
        root = Path(tmp)
        home, cwd = roots(root)
        home.chmod(0o700)
        cwd.chmod(0o700)
        seed_siwc(home)
        relative = "references/runtime/status.txt"
        bundle = home / ".ansa/skills/route"
        resource = bundle / relative
        resource.parent.mkdir(parents=True)
        source = bundle / "SKILL.md"
        source.write_text(f"---\nname: route\ndescription: Read runtime status\n---\nRead {relative}.")
        source.chmod(0o600)
        original = ("old status line\n" * 700) + "pinned tail\n"
        changed = "new status line\n"
        resource.write_text(original)
        provider = root / "file-benchmark"
        provider.mkdir()
        env = dict(HOME=str(home), XDG_STATE_HOME=str(root / "xdg"),
                   PATH=os.environ["PATH"], TERM="xterm", LC_ALL="C", NO_COLOR="1")
        session = None
        for run_index, expected in enumerate((original, original, changed)):
            for old in provider.iterdir():
                old.unlink()
            args = ["--frontend-fixture", str(root), "siwc-carbon"]
            if run_index == 1:
                args.append(session)
            screen = Pty(str(adapter), root, home, cwd, "", size=(110, 36), argv=args, base_env=env)
            screen.vt = Terminal(110, 36)

            def request(index):
                path = provider / f"request-{index}.json"
                until(screen, lambda _: path.is_file(), f"SIWC request {index}")
                return json.loads(path.read_bytes())

            def respond(index, item):
                tmp = provider / f"reply-{index}.tmp"
                tmp.write_text(json.dumps([item]))
                tmp.rename(tmp.with_suffix(".json"))

            def tool(index, name, args):
                call = f"call-{run_index}-{index}"
                respond(index, {"type": "function_call", "id": f"item-{call}", "call_id": call,
                                "namespace": "omh", "name": name, "arguments": json.dumps(args),
                                "status": "completed"})
                following = request(index + 1)
                outputs = [entry for entry in following["input"]
                           if entry.get("type") == "function_call_output" and entry["call_id"] == call]
                assert len(outputs) == 1, outputs
                return json.loads(outputs[0]["output"])

            try:
                until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "Carbon ready", timeout=25)
                if run_index == 0:
                    session, = (p.name for p in (home / ".ansa/sessions").iterdir() if p.is_dir())
                    resource.write_text(changed)
                local(screen, f"/route inspect status {run_index}")
                first = request(0)
                tools = {tool["name"] for namespace in first["tools"] for tool in namespace.get("tools", [])}
                assert "read_skill_resource" in tools, sorted(tools)
                invocation = tool(0, "read_skill", {"name": "route"})
                assert relative in invocation["body"]
                expected_digest = hashlib.sha256(expected.encode()).hexdigest()
                index, offset, parts = 1, 0, []
                while True:
                    page = tool(index, "read_skill_resource", {"name": "route", "path": relative, "offset": offset})
                    assert (page["encoding"], page["sha256"], page["offset"]) == ("utf8", expected_digest, offset)
                    parts.append(page["body"])
                    index += 1
                    if page["next_offset"] is None:
                        break
                    assert page["next_offset"] == offset + len(page["body"].encode()) and page["next_offset"] > offset
                    offset = page["next_offset"]
                assert "".join(parts) == expected
                assert len(parts) == (2 if run_index < 2 else 1), len(parts)
                done = f"Resource verified {run_index}."
                respond(index, {"type": "message", "id": f"final-{run_index}", "role": "assistant",
                                "status": "completed", "content": [{"type": "output_text", "text": done}]})
                until(screen, lambda frame: done in frame and "Ctrl+C stop" not in screen.vt.line(-2), "completed")
                local(screen, "/exit")
                result = screen.finish()
                assert result["exit"] == 0 and result["termios_restored"] and result["flags_restored"], result
            finally:
                screen.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", required=True, type=Path)
    run(parser.parse_args().adapter.resolve())
    print("PASS: saved nested skill bytes across a live edit, resumed session, and fresh session")
