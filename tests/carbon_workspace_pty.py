"""Production Carbon workspace acceptance with synthetic homes and real PTYs."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import socket
import subprocess
import tempfile
import termios
import time

from cli_progress_pty import Terminal, copied, roots
from parity.frontend_io import Pty, environment, journals
from parity import session_cases


def visible(screen):
    screen.vt.update(screen.raw)
    return "\n".join(screen.vt.line(row) for row in range(screen.vt.rows))


def until(screen, predicate, label, timeout=6):
    deadline = time.monotonic() + timeout
    while not predicate(visible(screen)):
        assert screen.child.poll() is None and time.monotonic() < deadline, (label, visible(screen))
        screen.drain(.01)


def start(binary, root, home, cwd, extra=None, argv_extra=(), model="gpt-6.1-sol"):
    shell = os.environ.get("ANSA_TEST_BASH") or shutil.which("bash")
    assert shell, "fixture requires Bash prompt integration"
    screen = Pty(str(binary), root, home, cwd, "", True, size=(100, 32),
                 argv=["--offline", "--cwd", str(cwd), *argv_extra],
                 extra_env={"SHELL": shell, **(extra or {})})
    screen.vt = Terminal(100, 32)
    until(screen, lambda text: "ANSA" in text and "Tab mode" in text and ready(screen, model), "first workspace frame")
    return screen


def escape(screen):
    screen.send(b"\x1b")
    for _ in range(8):
        screen.drain(.01)


def activity_open(screen):
    return any(line.rsplit("│", 1)[-1].strip() == "Terminals"
               or line.rsplit("│", 1)[-1].strip().startswith("Terminals · Events ")
               for line in visible(screen).splitlines())


def open_activity(screen):
    screen.send(b"\x07")
    until(screen, lambda _: activity_open(screen), "Terminals Activity opened")


def close_activity(screen):
    escape(screen)
    until(screen, lambda _: not activity_open(screen), "Terminals Activity closed")


def select_result(screen, label):
    until(screen, lambda _: activity_open(screen), "select a result in Terminals Activity")
    screen.send("G")
    paint_quiet(screen)
    for _ in range(screen.vt.rows * 2):
        screen.send(b"\x1b[A")
        paint_quiet(screen)
        if any(line.lstrip().startswith("› ") and label in line for line in activity_body(screen).splitlines()):
            return
    raise AssertionError((label, visible(screen)))


def body(screen):
    visible(screen)
    return "\n".join(screen.vt.line(row) for row in range(3, screen.vt.rows - 5))


def activity_body(screen):
    return "\n".join(line.partition("│")[2].lstrip() for line in body(screen).splitlines())


def popup_text(screen):
    visible(screen)
    return "\n".join(line.split("│", 1)[1].rsplit("│", 1)[0]
                     for line in (screen.vt.line(row) for row in range(screen.vt.rows))
                     if line.count("│") >= 2)


def mouse(screen, button, column, row, release=False):
    screen.send(f"\x1b[<{button};{column + 1};{row + 1}{'m' if release else 'M'}")


def paint_quiet(screen):
    # Hit targets belong to a completed paint. Seeing an input row can precede
    # the trailing status writes, so wait for the retained frame to settle.
    deadline = time.monotonic() + 1
    quiet = 0
    while quiet < 3:
        before = len(screen.raw)
        screen.drain(.01)
        visible(screen)
        quiet = quiet + 1 if len(screen.raw) == before else 0
        assert screen.child.poll() is None and time.monotonic() < deadline, "click frame readiness"


def click(screen, column, row):
    paint_quiet(screen)
    mouse(screen, 0, column, row)
    mouse(screen, 0, column, row, release=True)


def completed(root, message):
    for directory in (root / "home/.ansa/sessions").iterdir():
        records = session_cases.decode({path.name: path.read_bytes() for path in directory.glob("part-*.log")})
        turns = {record["turn"] for record in records if record["kind"] == "accepted" and record["text"] == message}
        if any(record["kind"] == "done" and record["turn"] in turns for record in records):
            return True
    return False


def ready(screen, model="gpt-6.1-sol"):
    return model in screen.vt.line(-2) and screen.vt.line(-4).startswith("  ›")


def local(screen, command):
    assert command.startswith("/") and "\n" not in command and "\r" not in command
    screen.send(command.rstrip() + "\r")


def approve_helpers(screen, prompt, *, refinement=False):
    until(screen, lambda frame: ready(screen) and "Ctrl+C stop" not in screen.vt.line(-2),
          "current turn settled before proposing helpers")
    if refinement:
        screen.send(prompt + "\r")
    else:
        local(screen, "/propose " + prompt)
    until(screen, lambda frame: "Start" in frame and "Refine" in frame and "Cancel" in frame,
          "interactive orchestration approval")
    screen.send(b"\r")
    until(screen, lambda frame: "Сводка готова" in frame and ready(screen), "coordinator's synthesis")
    assert "Синтетический результат проверки" not in visible(screen), "helper report shown as a chat message"


def agents_open(screen):
    return any(re.search(r"(?:^|│ )Agents\s*$", line)
               for line in visible(screen).splitlines())


def reopen_agents(screen, root, cwd, parent_id):
    local(screen, "/exit")
    assert screen.finish()["exit"] == 0
    binary = screen.child.args[0]
    resumed = Pty(binary, root, root / "home", cwd, "", True, size=(140, 38),
                  argv=["--frontend-fixture", str(root), "siwc-carbon", parent_id])
    resumed.vt = Terminal(140, 38)
    screen.additional_screens = [("archived-agents", resumed)]
    until(resumed, lambda frame: "Tab mode" in frame and ready(resumed, "gpt-6.2-sol"),
          "saved conversation restored")
    resumed.send(b"\x14")
    until(resumed, lambda _: agents_open(resumed), "opened saved Agents panel")
    return resumed


def open_helper(screen, by_mouse=False):
    local(screen, "/agents")
    until(screen, lambda frame: agents_open(screen) and helper_title(frame), "helper cards in Activity")
    if by_mouse:
        paint_quiet(screen)
        row = next(row for row in range(screen.vt.rows) if helper_title(screen.vt.line(row)))
        line = screen.vt.line(row)
        title = next(title for title in ("Найти файлы", "Проверить, достаточно") if title in line)
        click(screen, line.index(title), row)
    else:
        paint_quiet(screen)
        screen.send(b"\t\r")
    until(screen, lambda frame: "Agent transcript" in frame and "Assignment" in frame
          and "Синтетический результат проверки" in frame, "read completed helper in the parent session")


def helper_title(text):
    return "Найти файлы" in text or "Проверить, достаточно" in text


def reading(screen):
    return "History" in screen.vt.line(1)


def records(root):
    result = []
    for directory in (root / "home/.ansa/sessions").iterdir():
        if directory.is_dir() and not directory.is_symlink():
            result.extend(session_cases.decode({path.name: path.read_bytes() for path in directory.glob("part-*.log")}))
    return result


def shell_ready(screen):
    return "Esc files" in visible(screen)


def inspector_first(screen):
    # At narrow sizes Files is stacked below the chat; its content row follows
    # the visible tabs and rule instead of occupying a fixed screen row.
    tabs = next(row for row in range(3, screen.vt.rows - 5)
                if "Files" in screen.vt.line(row) and "Source" in screen.vt.line(row))
    return screen.vt.line(tabs + 2)


def terminal(screen):
    local(screen, "/files")
    until(screen, lambda frame: "q terminal" in frame, "Files inspector")
    screen.send("q")
    until(screen, lambda frame: "Terminal ·" in frame and shell_ready(screen), "embedded shell ready")


def seed_history(binary, root, cwd, count=20):
    session = None
    for index in range(count):
        argv = [str(binary), "--offline", "--cwd", str(cwd)]
        if session:
            argv += ["--session", session]
        # A tall first message forces traversal across canonical pages rather
        # than proving only a short local screen scroll.
        text = ("HISTORY_FIRST\n" + "\n" * 80 + "HISTORY_FIRST_END") if index == 0 else f"HISTORY_SEED_{index:02}"
        result = subprocess.run([*argv, text], env=environment(root / "home", root, True),
                                capture_output=True, timeout=6)
        assert result.returncode == 0 and result.stdout == b"OMH_TOOL_OK:OMH_FIXED_VALUE_42\n", result.returncode
        session = re.search(rb"ansa session ([a-zA-Z0-9_-]+) ", result.stderr)[1].decode()
    return session


def archived_conversations(screen, root, cwd):
    ids = []
    for index in range(35):
        result = subprocess.run([screen.child.args[0], "--offline", "--cwd", str(cwd),
                                 f"ARCHIVE_CHAT_{index:02}"], env=environment(root / "home", root, True),
                                check=True, capture_output=True, timeout=6)
        ids.append(re.search(rb"ansa session ([a-zA-Z0-9_-]+) ", result.stderr)[1].decode())
    local(screen, "/sessions")
    until(screen, lambda _: "ARCHIVE_CHAT_34" in popup_text(screen), "most recent conversations")
    screen.send(b"\x1b[B" * 40)
    until(screen, lambda _: "Older conversations" in popup_text(screen), "older-page selection")
    screen.send(b"\r")
    until(screen, lambda _: "ARCHIVE_CHAT_01" in popup_text(screen), "older saved conversations")
    escape(screen)
    for index in [*range(18), 0]:
        local(screen, f"/sessions {ids[index]}")
        until(screen, lambda frame: f"> ARCHIVE_CHAT_{index:02}" in frame
              and ready(screen), "reopen durable conversation after live slots filled")
    local(screen, "/exit")
    return "normal"


def mouse_history_send_and_child_escape(screen, root, cwd):
    session = seed_history(screen.child.args[0], root, cwd)
    local(screen, f"/sessions {session}")
    until(screen, lambda frame: "HISTORY_SEED_19" in frame and ready(screen), "seeded tail")
    draft = "HISTORY_DRAFT Ж界😀 jkgG"
    screen.send(draft)
    until(screen, lambda frame: screen.vt.line(-4) == f"  › {draft}", "history draft")
    before = journals(root)
    escape(screen)
    until(screen, lambda frame: not reading(screen) and "HISTORY_SEED_19" in body(screen), "root Esc stays at latest")
    escape(screen)
    assert not reading(screen) and screen.vt.line(-4) == f"  › {draft}"
    for _ in range(180):
        mouse(screen, 64, 2, 5)
        for _ in range(3): screen.drain(.01)
        if "  > HISTORY_FIRST" in body(screen).splitlines(): break
    else:
        raise AssertionError("mouse cannot reach the first canonical message")
    assert reading(screen) and screen.vt.line(-4) == f"  › {draft}"
    anchor = body(screen)
    screen.send(b"\x1bg\x1bG\x1bk\x1bj\x1b\xd0\x96")
    for _ in range(8): screen.drain(.01)
    assert reading(screen) and body(screen) == anchor and screen.vt.line(-4) == f"  › {draft}", "Alt keys changed conversation or reading anchor"
    screen.send(" TYPED_WHILE_READING")
    until(screen, lambda frame: screen.vt.line(-4).endswith("TYPED_WHILE_READING"), "typing while reading")
    submitted = draft + " TYPED_WHILE_READING"
    assert body(screen) == anchor and journals(root) == before, "typing moved reading anchor or dispatched a turn"
    screen.send(b"\r")
    until(screen, lambda frame: not reading(screen) and "TYPED_WHILE_READING" in body(screen), "Enter returned to latest and showed the submitted message")
    until(screen, lambda frame: completed(root, submitted) and ready(screen), "send while reading completed")
    assert sum(row["kind"] == "accepted" and row["text"] == submitted for row in records(root)) == 1
    approve_helpers(screen, "Запусти субагента: CHILD_HISTORY_TASK")
    open_helper(screen, by_mouse=True)
    before = journals(root)
    screen.send(b"jk")
    paint_quiet(screen)
    assert screen.vt.line(-4).strip() == "›" and "Tab → chat" in screen.vt.line(-2)
    screen.send(b"\t")
    screen.send("CHILD_DRAFT Ж")
    paint_quiet(screen)
    assert screen.vt.line(-4) == "  › CHILD_DRAFT Ж" and "Agent transcript" in visible(screen)
    mouse(screen, 64, 2, 5)
    screen.send(b"\x1bg")
    for _ in range(8): screen.drain(.01)
    assert "Agent transcript" in visible(screen) and journals(root) == before
    escape(screen)
    until(screen, lambda _: agents_open(screen) and ready(screen), "Esc restores the agent list")
    escape(screen)
    until(screen, lambda _: not agents_open(screen) and ready(screen), "Esc closes the agent list")


def split_source_scroll(screen, root, cwd):
    marker = "CHAT_STABLE_MARKER"
    screen.send(f"{marker}\r")
    until(screen, lambda frame: completed(root, marker) and ready(screen), "stable chat completion")
    (cwd / "source.rs").write_text("".join(f"SRC_{index:03} let value = {index};\n" for index in range(100)))
    at = len(screen.raw)
    screen.resize(120, 32)
    screen.vt = Terminal(120, 32)
    screen.wait(b"\x1b[H\x1b[2J", since=at)
    local(screen, "/files source.rs")
    panel_width = max((screen.vt.cols - 1) * 2 // 5, 34)
    chat_width = screen.vt.cols - 1 - panel_width - 3
    right = chat_width + 3
    first_source = lambda: "".join(screen.vt.cells[6][right:]).rstrip()
    until(screen, lambda frame: marker in body(screen) and first_source().startswith("SRC_000"), "split Source ready")
    paint_quiet(screen)
    left = tuple(tuple(row[:chat_width]) for row in screen.vt.cells[3:-5])
    at = len(screen.raw)
    screen.send("jjjjj")
    until(screen, lambda frame: first_source().startswith("SRC_005"), "right Source scrolled")
    paint_quiet(screen)
    delta = screen.raw[at:]
    assert left == tuple(tuple(row[:chat_width]) for row in screen.vt.cells[3:-5]), "Source scroll moved the chat"
    assert b"\x1b[2K" not in delta and b"\x1b[2J" not in delta, "Source scroll cleared complete rows"
    assert marker.encode() not in delta, "Source scroll repainted stable chat text"

    # Mouse paging in the chat changes its reading state while the right pane
    # keeps its position. j/k/g/G then belong to the ordinary chat draft.
    click(screen, 2, 3)
    mouse(screen, 64, 2, 5)
    until(screen, lambda frame: reading(screen) and first_source().startswith("SRC_005"), "mouse targeted the chat")
    screen.send("FOCUS_DRAFT Ж界😀 jkgG")
    until(screen, lambda frame: screen.vt.line(-4) == "  › FOCUS_DRAFT Ж界😀 jkgG", "chat navigation letters remain literal")
    assert first_source().startswith("SRC_005"), "typing in chat scrolled Files"


def markdown_source_preview(screen, root, cwd):
    words = " ".join(f"WORD{index:04}" for index in range(800))
    lines = ["# PREVIEW_HEADING", "", "**bold** *italic* [LINK_LABEL](https://example.invalid/path)", "",
             "- list item Ж界😀", "  - nested item", "", "```rust",
             'let literal = "**stay** [code](not-a-link)";', "```", "",
             "WRAP_START" + "界" * 60 + "END_WRAP", "", words, "", "## PREVIEW_BOTTOM"]
    source = "\n".join(lines) + "\n"
    (cwd / "preview.md").write_text(source)
    before = journals(root)
    local(screen, "/files preview.md")
    until(screen, lambda frame: "# PREVIEW_HEADING" in frame and "**bold**" in frame, "Markdown Source")
    screen.send("p")
    until(screen, lambda frame: "PREVIEW_HEADING" in frame and "# PREVIEW_HEADING" not in frame and "END_WRAP" in frame, "styled wrapped Markdown Preview")
    text = body(screen)
    assert "LINK_LABEL" in text and "[LINK_LABEL](" not in text and "https://example.invalid" not in text
    assert "**bold**" not in text and "*italic*" not in text
    assert '**stay** [code](not-a-link)' in text, "Preview changed code literals"
    assert "list item Ж界😀" in text and "nested item" in text and "WRAP_START" in text
    screen.send("G")
    until(screen, lambda frame: "PREVIEW_BOTTOM" in frame, "Preview bottom is reachable")
    screen.send(f":{lines.index(words) + 1}\r")
    until(screen, lambda frame: "WORD0000" in inspector_first(screen), "Preview source-line jump")
    initial = inspector_first(screen)
    screen.send(b"\x1b[6~")
    until(screen, lambda frame: "WORD" in inspector_first(screen) and inspector_first(screen) != initial, "Preview scrolled within one source paragraph")
    anchor = int(re.search(r"WORD(\d{4})", inspector_first(screen))[1])
    assert anchor > 0
    at = len(screen.raw)
    screen.resize(60, 24)
    screen.vt = Terminal(60, 24)
    screen.wait(b"\x1b[H\x1b[2J", since=at)
    until(screen, lambda frame: "WORD" in inspector_first(screen), "Preview reflow after resize")
    reflowed = int(re.search(r"WORD(\d{4})", inspector_first(screen))[1])
    assert reflowed <= anchor < reflowed + 7, ("resize lost paragraph reading position", anchor, reflowed)
    screen.send("G")
    until(screen, lambda frame: "PREVIEW_BOTTOM" in frame, "resized Preview bottom")
    screen.send("sg")
    until(screen, lambda frame: "# PREVIEW_HEADING" in frame and "**bold**" in frame, "Source remains original after Preview")
    assert (cwd / "preview.md").read_text() == source and journals(root) == before


def inline_tool_details(screen, root, cwd):
    screen.send("TOOLS_TASK\r")
    until(screen, lambda frame: completed(root, "TOOLS_TASK") and ready(screen)
          and "OMH_TOOL_OK" in frame and "get_test_value" in frame,
          "completed tool and assistant reply in the main chat")
    chat = body(screen)
    assert chat.index("TOOLS_TASK") < chat.index("get_test_value") < chat.index("OMH_TOOL_OK")
    assert chat.count("get_test_value") == 1 and "get_test_value · done" in chat
    assert "Arguments" not in chat and "value: OMH_FIXED_VALUE_42" not in chat
    screen.send("TOOLS_DRAFT Ж")
    until(screen, lambda frame: screen.vt.line(-4) == "  › TOOLS_DRAFT Ж", "tool draft")
    open_activity(screen)
    until(screen, lambda _: "> get_test_value" in activity_body(screen), "compact completed tool in Activity")
    compact = activity_body(screen)
    headers = [line for line in compact.splitlines() if re.match(r"[>v] get_test_value\b", line)]
    assert len(headers) == 1 and "done" in headers[0], "tool lifecycle was split into duplicate rows"
    assert "prepared" not in compact and "KnownResult" not in compact and "Arguments" not in compact
    row = next(row for row in range(3, screen.vt.rows - 5) if "> get_test_value" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("> get_test_value"), row)
    until(screen, lambda frame: "Arguments" in body(screen) and "Output" in body(screen), "tool row opened inline")
    expanded = activity_body(screen)
    assert "value: OMH_FIXED_VALUE_42" in expanded and "ok: true" in expanded
    assert '{"ok"' not in expanded and "KnownResult" not in expanded, "details exposed the raw protocol instead of readable values"
    assert [row["invocation"]["arguments"] for row in records(root) if row["kind"] == "intent"] == [{}], "display projection changed the invocation arguments"
    assert len([line for line in expanded.splitlines() if re.match(r"(?:› )?[>v] get_test_value\b", line)]) == 1
    assert screen.vt.line(-4) == "  › TOOLS_DRAFT Ж"
    row = next(row for row in range(3, screen.vt.rows - 5) if "v get_test_value" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("v get_test_value"), row)
    until(screen, lambda frame: "Arguments" not in body(screen) and "> get_test_value" in body(screen), "tool row collapsed")

    # Dragging a tool row selects text rather than activating its click target.
    paint_quiet(screen)
    row = next(row for row in range(3, screen.vt.rows - 5) if "> get_test_value" in screen.vt.line(row))
    column = screen.vt.line(row).index("get_test_value")
    at = len(screen.raw)
    mouse(screen, 0, column, row)
    mouse(screen, 32, column + len("get_test_value") - 1, row)
    mouse(screen, 0, column + len("get_test_value") - 1, row, release=True)
    assert copied(screen, at) == "get_test_value", "tool-row drag did not copy the displayed text"
    screen.send(b"\x0f")
    until(screen, lambda frame: "Arguments" in body(screen) and "Output" in body(screen), "Ctrl+O opened tool details")
    assert screen.vt.line(-4) == "  › TOOLS_DRAFT Ж"
    before = journals(root)
    row = next(row for row in range(3, screen.vt.rows - 5) if "Full output" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("Full output"), row)
    until(screen, lambda frame: "value: OMH_FIXED_VALUE_42" in frame and "j/k lines" in frame, "complete readable output inspector")
    assert screen.vt.line(-4) == "  › TOOLS_DRAFT Ж"
    output_before = body(screen)
    screen.send("Ж界😀")
    screen.send(b"\x1b[200~" + "Паста Ж界😀\n/exit".encode() + b"\x1b[201~")
    screen.send(b"\x7f\x08\x1b[3~")
    for _ in range(8): screen.drain(.01)
    assert screen.vt.line(-4) == "  › TOOLS_DRAFT Ж", "read-only output accepted Unicode, paste or deletion into the draft"
    assert body(screen) == output_before and journals(root) == before, "read-only output input changed the view or canonical journal"
    escape(screen)
    until(screen, lambda _: activity_open(screen) and "get_test_value" in activity_body(screen), "output inspector returned to Activity")
    close_activity(screen)
    assert "get_test_value · done" in body(screen) and "value: OMH_FIXED_VALUE_42" not in body(screen)
    assert journals(root) == before and screen.vt.line(-4) == "  › TOOLS_DRAFT Ж"


def input_and_copy(screen, root, cwd):
    until(screen, lambda frame: "Ctrl+F Files" in frame and "Ctrl+T Agents" in frame,
          "available shortcuts on the idle workspace")
    before = journals(root)
    text = "Привет Ж界😀\n/exit is pasted text"
    screen.send(b"\x1b[200~" + text.encode() + b"\x1b[201~")
    until(screen, lambda frame: "/exit is pasted text" in frame, "multiline paste")
    assert journals(root) == before, "paste dispatched a command before Enter"
    screen.send(b"\r")
    until(screen, lambda frame: "OMH_TOOL_OK:OMH_FIXED_VALUE_42" in frame, "completed reply")
    at = len(screen.raw)
    screen.send(b"\x19")
    assert text in copied(screen, at)
    frame = visible(screen)
    assert all(hint not in frame for hint in ["PgUp", "PgDn", "↑/↓"])
    screen.send("draft Ж界😀")
    until(screen, lambda frame: "draft Ж界😀" in frame, "draft")
    mouse(screen, 64, 2, 4)
    until(screen, lambda frame: reading(screen), "mouse reading")
    screen.resize(48, 16)
    screen.vt = Terminal(48, 16)
    until(screen, lambda frame: "draft Ж界😀" in frame, "narrow draft preserved")
    screen.resize(100, 32)
    screen.vt = Terminal(100, 32)
    escape(screen)
    until(screen, lambda frame: not reading(screen) and "draft Ж界😀" in frame, "return to composer")


def mouse_copy(screen, root, cwd):
    model = "gpt-6.1-sol"
    screen.send("MOUSE_COPY Ж界😀\r")
    until(screen, lambda frame: completed(root, "MOUSE_COPY Ж界😀") and ready(screen), "mouse-copy conversation content")
    paint_quiet(screen)
    row = next(row for row in range(3, screen.vt.rows - 5) if screen.vt.line(row).startswith("  > MOUSE_COPY"))
    before = journals(root)
    at = len(screen.raw)
    mouse(screen, 0, 4, row)
    mouse(screen, 32, 4 + len("MOUSE_COPY") - 1, row)
    screen.wait(b"\x1b[7mM", at)
    before_resize = len(screen.raw)
    screen.resize(80, 20)
    screen.vt = Terminal(80, 20)
    screen.wait(b"\x1b[7mMOUSE_COPY", before_resize)
    until(screen, lambda frame: model in screen.vt.line(-2) and "Message agent" not in screen.vt.line(-2), "compact status after resize")
    mouse(screen, 0, 4 + len("MOUSE_COPY") - 1, row, release=True)
    text = copied(screen, at)
    assert text == "MOUSE_COPY" and "\x1b" not in text, repr(text)
    assert journals(root) == before, "selection or resize changed the canonical conversation"
    until(screen, lambda frame: screen.vt.line(-2).split().count(model) == 1 and model not in screen.vt.line(0),
          "one model in the narrow footer")
    for _ in range(2):
        paint_quiet(screen)
        row = next(row for row in range(3, screen.vt.rows - 5) if screen.vt.line(row).startswith("  > MOUSE_COPY"))
        at = len(screen.raw)
        mouse(screen, 0, 4, row)
        mouse(screen, 32, 4 + len("MOUSE_COPY") - 1, row)
        mouse(screen, 0, 4 + len("MOUSE_COPY") - 1, row, release=True)
        assert copied(screen, at) == "MOUSE_COPY"
    assert journals(root) == before, "copies changed the canonical conversation"
    screen.send("AFTER_SELECT Ж\r")
    until(screen, lambda frame: not reading(screen) and "> AFTER_SELECT Ж" in body(screen), "Enter sent after repeated drag copies")
    until(screen, lambda frame: completed(root, "AFTER_SELECT Ж") and ready(screen), "post-selection message completed")
    assert sum(row["kind"] == "accepted" and row["text"] == "AFTER_SELECT Ж" for row in records(root)) == 1


def selection_scroll(screen, root, cwd):
    (cwd / "panel").mkdir()
    (cwd / "panel" / "notes.txt").write_text("INSPECTOR_NEVER_COPY\n")
    session = seed_history(screen.child.args[0], root, cwd, count=34)
    local(screen, f"/sessions {session}")
    until(screen, lambda frame: "HISTORY_SEED_33" in frame and ready(screen), "selectable canonical tail")
    screen.resize(126, 32)
    screen.vt = Terminal(126, 32)
    local(screen, "/files")
    until(screen, lambda frame: "panel/" in frame and "l directory" in frame, "split file listing")
    screen.send(b"\r")
    paint_quiet(screen)
    assert "panel/" in visible(screen), "Enter entered a directory"
    screen.send("l")
    until(screen, lambda frame: "notes.txt" in frame, "l entered the selected directory")
    screen.send("h")
    until(screen, lambda frame: "panel/" in frame, "h returned to the parent")
    escape(screen)
    local(screen, "/files panel/notes.txt")
    until(screen, lambda frame: "INSPECTOR_NEVER_COPY" in frame and "HISTORY_SEED_33" in frame, "split pane for selection")
    paint_quiet(screen)
    row = next(row for row in range(3, 27) if "HISTORY_SEED_33" in screen.vt.line(row))
    first = body(screen)
    at = len(screen.raw)
    mouse(screen, 0, len("  > HISTORY_SEED_33") - 1, row)
    mouse(screen, 32, 10, 3)
    until(screen, lambda frame: body(screen) != first and reading(screen), "drag at the top edge scrolls")
    for _ in range(240):
        mouse(screen, 64, 6, 5)
        screen.drain(.014)
        if "> HISTORY_FIRST" in body(screen):
            break
    else:
        raise AssertionError("selection did not scroll across a journal page")
    row = next(row for row in range(3, 27) if "> HISTORY_FIRST" in screen.vt.line(row))
    paint_quiet(screen)
    mouse(screen, 0, 4, row, release=True)
    text = copied(screen, at)
    assert "HISTORY_FIRST" in text and "HISTORY_SEED_33" in text, text[-500:]
    assert "INSPECTOR_NEVER_COPY" not in text and "Files" not in text and "\x1b" not in text
    assert screen.raw[at:].count(b"\x1b]52;c;") == 1
    before = journals(root)
    open_activity(screen)
    until(screen, lambda _: "get_test_value" in activity_body(screen), "operation history in Terminals")
    assert "HISTORY_FIRST" not in activity_body(screen) and "HISTORY_SEED_33" not in activity_body(screen)
    for _ in range(8):
        screen.send(b"\x1b[5~")
        paint_quiet(screen)
        if "Terminals · Events " in body(screen):
            break
    else:
        raise AssertionError("Activity did not cross a journal page")
    assert "get_test_value" in activity_body(screen), "canonical operations disappeared on the older page"
    screen.send("G")
    until(screen, lambda _: activity_open(screen) and "Terminals · Events " not in body(screen),
          "return to latest operation history")
    close_activity(screen)
    assert reading(screen) and journals(root) == before, "Activity paging changed chat reading state or journal"


def branches(screen, root, cwd):
    screen.send("parent-marker\r")
    until(screen, lambda frame: "OMH_TOOL_OK:OMH_FIXED_VALUE_42" in frame, "parent completion")
    local(screen, "/fork")
    until(screen, lambda frame: "Fork" in screen.vt.line(1), "fork conversation")
    assert "parent-marker" in visible(screen)
    screen.send("child-marker\r")
    until(screen, lambda frame: "child-marker" in screen.vt.line(1) and completed(root, "child-marker") and ready(screen), "fork completion")
    escape(screen)
    until(screen, lambda frame: "child-marker" not in screen.vt.line(1) and "parent-marker" in frame, "parent return")
    assert "child-marker" not in visible(screen)
    answer = "OMH_TOOL_OK:OMH_FIXED_VALUE_42"

    def wide_panes():
        lines = visible(screen).splitlines()
        return ("\n".join(line.partition("│")[0] for line in lines if "│" in line),
                "\n".join(line.partition("│")[2] for line in lines if "│" in line))

    def both_conversations_visible(_):
        main, side = wide_panes()
        return ("Main conversation" in main and "› Main chat" in main and "parent-marker" in main and answer in main and "/btw · read-only · Esc → main chat" in side
                and "side-marker" in side and answer in side and completed(root, "side-marker"))

    local(screen, "/btw side-marker")
    until(screen, both_conversations_visible, "parent and completed BTW side by side")
    assert "parent-marker" in screen.vt.line(1) and "side-marker" not in screen.vt.line(1)
    assert "side-marker" not in wide_panes()[0]
    row = next(row for row in range(screen.vt.rows) if "│ ›" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("│") + 4, row)
    screen.send("side-followup")
    until(screen, lambda _: "› side-followup" in wide_panes()[1], "draft in the BTW composer")
    screen.send(b"\r")
    def both_side_answers(_):
        # A restored parent answer may precede the two side turns in this pane.
        side = wide_panes()[1]
        _, first, rest = side.partition("> side-marker")
        first_reply, second, second_reply = rest.partition("> side-followup")
        return (first and second and first_reply.count(answer) == 1
                and second_reply.count(answer) == 1 and completed(root, "side-followup"))

    until(screen, both_side_answers, "second BTW answer")
    assert "side-followup" not in wide_panes()[0]
    side_sessions = []
    for session in (root / "home/.ansa/sessions").iterdir():
        info = json.loads((session / "info.json").read_text())
        if info.get("kind") == "btw":
            side_sessions.append(session)
    side, = side_sessions
    accepted = [record for record in session_cases.decode({
        path.name: path.read_bytes() for path in side.glob("part-*.log")
    }) if record["kind"] == "accepted"]
    assert [(record["text"], record["mode"]) for record in accepted] == [
        ("side-marker", "plan"), ("side-followup", "plan"),
    ]
    screen.resize(54, 30)
    screen.vt = Terminal(54, 30)
    until(screen, lambda frame: "/btw · read-only · Esc → main chat" in frame and "side-followup" in frame
          and "parent-marker" in frame and frame.count(answer) >= 2, "stacked BTW after terminal resize")
    escape(screen)
    until(screen, lambda frame: "/btw · read-only" not in frame and "parent-marker" in frame
          and ready(screen), "side parent return")
    assert "side-marker" not in visible(screen) and "side-followup" not in visible(screen)
    screen.resize(100, 32)
    screen.vt = Terminal(100, 32)
    until(screen, lambda _: ready(screen), "parent ready after terminal resize")
    local(screen, "/sessions")
    until(screen, lambda frame: "Project sessions" in frame and "Choose a conversation" in frame and "child-marker" in frame, "session picker with saved conversation titles")
    assert "parent-marker" in popup_text(screen) and "child-marker" in popup_text(screen)
    assert "side-marker" not in popup_text(screen), "side conversation leaked into the main/fork picker"
    assert not re.search(r"\bs_\d+_", screen.vt.line(1)), "conversation breadcrumb uses storage IDs as titles"
    escape(screen)


def files_and_terminal(screen, root, cwd):
    (cwd / "notes.md").write_text("# Fixture heading\n\n**content**\n")
    local(screen, "/files notes.md")
    until(screen, lambda frame: "read-only" in frame and "Fixture heading" in frame, "file source")
    screen.send("p")
    until(screen, lambda frame: "Fixture heading" in frame and "**content**" not in frame, "Markdown preview")
    screen.send("d")
    until(screen, lambda frame: "Diff unavailable" in frame, "non-Git diff explicit")
    before = journals(root)
    screen.send("q")
    until(screen, lambda frame: "Terminal ·" in frame and shell_ready(screen), "file inspector opened embedded terminal")
    screen.send("ANSA_PTY_VALUE=CONSOLE_ONLY; export ANSA_PTY_VALUE; printf '%s:%s\\n' \"$ANSA_PTY_VALUE\" \"$$\" > terminal-state; printf CONSOLE_ONLY\r")
    until(screen, lambda frame: (cwd / "terminal-state").exists() and "CONSOLE_ONLY" in frame and shell_ready(screen), "manual shell output")
    state = (cwd / "terminal-state").read_text()
    escape(screen)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "prompt Esc returned to Files")
    screen.send("q")
    until(screen, lambda frame: shell_ready(screen), "same terminal reopened")
    screen.send("printf '%s:%s\\n' \"$ANSA_PTY_VALUE\" \"$$\" > terminal-state-again; false; printf ' STATUS:%s ' \"$?\"\r")
    until(screen, lambda frame: (cwd / "terminal-state-again").exists() and "STATUS:1" in frame and shell_ready(screen), "persistent shell environment and status")
    assert (cwd / "terminal-state-again").read_text() == state, "q created a second shell or lost its environment"
    terminal_copy_then_input(screen, root, cwd)
    escape(screen)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "terminal returned to files again")
    escape(screen)
    until(screen, lambda frame: "q terminal" not in frame, "Files returned to chat")
    assert "CONSOLE_ONLY" not in body(screen), "manual terminal output leaked into model conversation"
    assert journals(root) == before, "manual shell activity entered the canonical journal"


def terminal_copy_then_input(screen, root, cwd):
    """New manual input must resume terminal painting after an OSC52 copy."""
    before = journals(root)
    canary, after = "PTY_OUTPUT_CANARY", "PTY_AFTER_COPY"
    # The complete canaries are absent from the echoed command text, so the VT
    # assertions prove child output rather than merely input echo.
    screen.send("printf '\\nPTY_%s_%s\\n' OUTPUT CANARY\r")
    until(screen, lambda frame: canary in frame and shell_ready(screen), "terminal output ready for selection")
    paint_quiet(screen)
    row = next(row for row in range(3, screen.vt.rows - 5) if canary in screen.vt.line(row))
    column = screen.vt.line(row).index(canary)
    at = len(screen.raw)
    mouse(screen, 0, column, row)
    mouse(screen, 32, column + len(canary) - 1, row)
    mouse(screen, 0, column + len(canary) - 1, row, release=True)
    assert copied(screen, at) == canary, "manual terminal selection did not copy its displayed output"
    screen.send("printf reached > terminal-copy-command; printf '\\nPTY_%s_%s\\n' AFTER COPY\r")
    until(screen, lambda frame: (cwd / "terminal-copy-command").exists()
          and (cwd / "terminal-copy-command").read_text() == "reached", "command after terminal selection executed")
    observation = {"label": "terminal-input-after-copy", "owned_marker": "terminal-copy-command",
                   "owned_marker_content": "reached", "new_output_visible": False}
    screen.observations.append(observation)
    try:
        until(screen, lambda frame: after in frame and shell_ready(screen), "terminal paints new output after copied selection", timeout=1.5)
    except AssertionError:
        # Preserve a concrete recovery proof before failing the regression.
        escape(screen)
        until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "Files after frozen terminal selection")
        screen.send("q")
        until(screen, lambda frame: after in frame and shell_ready(screen), "new child output becomes visible after reopening terminal")
        observation["visible_after_reopen"] = True
        raise AssertionError("terminal command executed, but copied selection hid new output until Files/reopen") from None
    observation["new_output_visible"] = True
    assert journals(root) == before, "manual terminal copying/input changed the canonical journal"


def editor_case(screen, root, cwd, cancel):
    (cwd / "notes.md").write_text("original\n")
    local(screen, "/files notes.md")
    until(screen, lambda frame: "read-only" in frame, "editor source")
    carbon_modes = termios.tcgetattr(screen.slave)
    screen.send("e")
    until(screen, lambda frame: "EDITOR_READY" in frame and "ANSA" in frame
          and "Editor · notes.md" in frame, "embedded editor visible")
    assert not screen.vt.alternate, "editor changed the outer alternate screen"
    assert termios.tcgetattr(screen.slave) == carbon_modes, "editor changed outer tty modes"
    if cancel:
        screen.send(b"\x03")
    else:
        screen.send(b"save\r")
    until(screen, lambda frame: "ANSA" in frame and "read-only" in frame, "file inspector restored")
    assert not screen.vt.alternate, "editor screen modes escaped pane"
    if not cancel:
        until(screen, lambda frame: "edited" in frame, "edited file reloaded")
        assert "edited" in (cwd / "notes.md").read_text()
    else:
        assert (cwd / "notes.md").read_text() == "original\n"
    assert os.tcgetpgrp(screen.master) == screen.child.pid, "editor owned the outer terminal"
    escape(screen)
    screen.send("after-editor")
    until(screen, lambda frame: "after-editor" in frame, "input after editor")


def editor_early_exit(screen, root, cwd, stopped=False):
    (cwd / "notes.md").write_text("original\n")
    local(screen, "/files notes.md")
    until(screen, lambda frame: "read-only" in frame, "early editor source")
    screen.send("e")
    marker = "editor_stopped" if stopped else "early exit contents"
    until(screen, lambda frame: "read-only" in frame and marker in frame, "early editor return")
    if stopped:
        assert not (cwd / "after-stop").exists(), "stopped editor was resumed"
    else:
        pidfile = cwd / "editor-child.pid"
        assert pidfile.exists(), "same-group child fixture never ran"
        pid = int(pidfile.read_text())
        deadline = time.monotonic() + 2
        while Path(f"/proc/{pid}/stat").exists():
            try:
                state = Path(f"/proc/{pid}/stat").read_text().split(") ", 1)[1].split()[0]
            except FileNotFoundError:
                break
            if state == "Z":
                break
            assert time.monotonic() < deadline, "editor left a live same-group child"
            screen.drain(.01)
    assert os.tcgetpgrp(screen.master) == screen.child.pid
    escape(screen)
    screen.send("parent-survived")
    until(screen, lambda frame: "parent-survived" in frame, "parent group survived")


def editor_missing(screen, root, cwd):
    (cwd / "notes.md").write_text("original\n")
    local(screen, "/files notes.md")
    until(screen, lambda frame: "read-only" in frame, "missing editor source")
    screen.send("e")
    until(screen, lambda frame: "Could not open editor" in frame, "missing editor diagnostic")
    assert os.tcgetpgrp(screen.master) == screen.child.pid
    escape(screen)
    screen.send("restored-after-error")
    until(screen, lambda frame: "restored-after-error" in frame, "input after editor error")


def normal_exit(screen, root, cwd):
    screen.send("question\r")
    until(screen, lambda frame: "OMH_TOOL_OK:OMH_FIXED_VALUE_42" in frame, "normal completed reply")
    deadline = time.monotonic() + 1.1
    while time.monotonic() < deadline:
        screen.drain(.01)
    assert "command_queue_full" not in visible(screen), "internal polling reported a user error"
    local(screen, "/exit")
    return "normal"


def terminal_interrupt_and_app_escape(screen, root, cwd):
    before = journals(root)
    terminal(screen)
    screen.send("printf token > draft-result")
    until(screen, lambda frame: "draft-result" in frame and shell_ready(screen), "Bash has an unfinished command")
    screen.send(b"\x1b[D" * len("n > draft-result"))
    screen.send(b"\x04")
    escape(screen)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "Escape leaves Bash prompt")
    assert not (cwd / "draft-result").exists(), "leaving the panel ran the command"
    screen.send("q")
    until(screen, lambda frame: "draft-result" in frame and shell_ready(screen), "Bash retains the command")
    screen.send("X\r")
    until(screen, lambda frame: (cwd / "draft-result").exists() and shell_ready(screen), "resumed command executes")
    assert (cwd / "draft-result").read_text() == "tokeX", "reopening the panel moved the cursor"
    screen.send("if true; then\r")
    until(screen, lambda frame: "if true; then" in frame and shell_ready(screen), "Bash continuation prompt")
    escape(screen)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "Escape leaves continuation prompt")
    screen.send("q")
    until(screen, lambda frame: shell_ready(screen), "Bash retained the continuation prompt")
    screen.send("printf OK > draft-multiline; fi\r")
    until(screen, lambda frame: (cwd / "draft-multiline").exists() and shell_ready(screen), "resumed continuation executes")
    screen.send("printf %s 'first")
    screen.send(b"\x16\n")
    screen.send("second' > draft-quoted")
    until(screen, lambda frame: "draft-quoted" in frame and shell_ready(screen), "Bash retains a quoted line break")
    escape(screen)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "Escape leaves quoted multiline input")
    screen.send("q")
    until(screen, lambda frame: "draft-quoted" in frame and shell_ready(screen), "Bash retains quoted multiline input")
    screen.send("\r")
    until(screen, lambda frame: (cwd / "draft-quoted").exists() and shell_ready(screen), "resumed quoted command executes")
    assert (cwd / "draft-quoted").read_text() == "first\nsecond"
    screen.send("printf ready > cancel-ready; sleep 30; printf bad > cancel-late\r")
    until(screen, lambda frame: (cwd / "cancel-ready").exists() and not shell_ready(screen), "real foreground process ready")
    screen.send(b"\x03")
    until(screen, lambda frame: shell_ready(screen), "Ctrl+C returned the same shell prompt")
    assert not (cwd / "cancel-late").exists(), "Ctrl+C did not terminate foreground work"
    screen.send("printf ready > app-ready; IFS= read -r -n 1 key; printf '%s' \"$key\" > app-key; printf APP_KEY_DONE\r")
    until(screen, lambda frame: (cwd / "app-ready").exists() and not shell_ready(screen), "foreground reader ready")
    escape(screen)
    until(screen, lambda frame: (cwd / "app-key").exists() and "APP_KEY_DONE" in frame and shell_ready(screen), "foreground app received Escape")
    assert (cwd / "app-key").read_bytes() == b"\x1b", "Escape navigated away instead of reaching the foreground reader"
    assert "Terminal ·" in visible(screen) and journals(root) == before
    assert os.tcgetpgrp(screen.master) == screen.child.pid, "manual shell stole the outer terminal foreground group"
    at = len(screen.raw)
    screen.resize(10, 7)
    screen.vt = Terminal(10, 7)
    until(screen, lambda frame: len(screen.raw) > at and "ansa" in frame.lower(), "tiny terminal inspector hidden after resize")
    screen.send(b"\tHIDDEN_SAFE")
    at = len(screen.raw)
    screen.resize(100, 32)
    screen.vt = Terminal(100, 32)
    screen.wait(b"\x1b[H\x1b[2J", since=at)
    until(screen, lambda frame: screen.vt.line(-4) == "  › HIDDEN_SAFE", "Tab at tiny size keeps input in composer")
    assert journals(root) == before, "hidden terminal input entered the model journal"
    screen.send(b"\x15")
    escape(screen)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "prompt Escape returns to Files")
    escape(screen)
    until(screen, lambda frame: "q terminal" not in frame, "Files Escape returns to chat")
    screen.send("SURVIVED_TERMINAL")
    until(screen, lambda frame: screen.vt.line(-4) == "  › SURVIVED_TERMINAL", "composer after foreground interrupt")
    assert journals(root) == before and not (cwd / "cancel-late").exists()


def click_files_tab(screen):
    visible(screen)
    row = next(row for row in range(3, screen.vt.rows - 5)
               if "Files" in screen.vt.line(row) and "Terminal" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("Files") + 1, row)
    until(screen, lambda frame: "q terminal" in frame and "Esc files" not in frame, "Files tab after shell exit")


def terminal_eof_and_exit(screen, root, cwd):
    before = journals(root)
    terminal(screen)
    screen.send("printf '%s' \"$$\" > first-shell.pid\r")
    until(screen, lambda frame: (cwd / "first-shell.pid").exists() and shell_ready(screen), "first shell identity")
    screen.send(b"\x04")
    until(screen, lambda frame: "Terminal exited" in frame, "Ctrl+D exits embedded shell only")
    assert screen.child.poll() is None and journals(root) == before
    click_files_tab(screen)
    screen.send("q")
    until(screen, lambda frame: shell_ready(screen), "q starts a new shell after explicit shell EOF")
    screen.send("printf '%s' \"$$\" > second-shell.pid; exit 7\r")
    until(screen, lambda frame: (cwd / "second-shell.pid").exists() and "Terminal exited" in frame, "exit 7 leaves workspace alive")
    assert (cwd / "first-shell.pid").read_text() != (cwd / "second-shell.pid").read_text()
    click_files_tab(screen)
    escape(screen)
    until(screen, lambda frame: "q terminal" not in frame, "chat after embedded shell exits")
    screen.send("AFTER_SHELL_EOF")
    until(screen, lambda frame: screen.vt.line(-4) == "  › AFTER_SHELL_EOF", "shell EOF did not close or corrupt composer")
    assert journals(root) == before, "shell EOF/exit mutated the model journal"


def outer_eof_cleans_terminal(screen, root, cwd):
    before = journals(root)
    terminal(screen)
    screen.send("sleep 30 & child=$!; printf '%s' \"$child\" > eof-child.pid; wait \"$child\"; printf bad > eof-late\r")
    until(screen, lambda frame: (cwd / "eof-child.pid").exists() and not shell_ready(screen), "manual child execution barrier")
    pid = int((cwd / "eof-child.pid").read_text())
    click(screen, 2, 3)
    screen.send(b"\x04")
    result = screen.finish()
    assert result["exit"] == 0 and result["termios_restored"] and result["flags_restored"], result
    try:
        state = Path(f"/proc/{pid}/stat").read_text().split(") ", 1)[1].split()[0]
    except FileNotFoundError:
        pass
    else:
        assert state == "Z", "outer EOF left a live manual terminal child"
    assert not (cwd / "eof-late").exists(), "outer EOF let manual work continue"
    assert journals(root) == before and not any(row["kind"] == "cancel" for row in records(root)), "outer EOF fabricated canonical terminal actions"
    return "normal"


def native_terminal_panel(screen, root, cwd):
    home = root / "home"
    catalog = home / ".ansa/sessions"
    started_from_home = start(screen.child.args[0], root, home, home)
    screen.additional_screens = [("home-startup", started_from_home)]
    assert "Agent terminal" not in visible(started_from_home)
    local(started_from_home, "/exit")
    started_from_home.result = started_from_home.finish()
    assert started_from_home.result["exit"] == 0 and started_from_home.result["termios_restored"]
    local(screen, "/agents")
    until(screen, lambda frame: agents_open(screen) and "Agents  Activity  Shell" in frame,
          "Agents exposes the terminal tabs")
    row = next(row for row in range(screen.vt.rows) if "Agents  Activity  Shell" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("Activity"), row)
    until(screen, lambda _: activity_open(screen), "Activity works before the agent has opened a shell")
    row = next(row for row in range(screen.vt.rows) if "Agents  Activity  Shell" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("Shell"), row)
    until(screen, lambda frame: "Agent terminal" in frame and "The agent has not opened a terminal yet" in frame,
          "managed terminal panel in the normal Carbon entry point")
    session, = catalog.glob("*/terminal-host-v1/terminal-v1.json")
    escape(screen)
    until(screen, lambda frame: "No activity" in frame and activity_open(screen), "Esc returned to Activity")
    close_activity(screen)
    screen.send("KEEP_FILES_DRAFT\x06")
    until(screen, lambda frame: "Files" in frame and "KEEP_FILES_DRAFT" in screen.vt.line(-4), "Ctrl+F opens files without submitting a draft")
    escape(screen)
    until(screen, lambda _: ready(screen), "Esc returns focus to draft")
    screen.send(b"\x15")
    screen.send("TERMINAL_DEMO\r")
    until(screen, lambda frame: completed(root, "TERMINAL_DEMO") and "terminal_create · done" in frame,
          "offline terminal creation is summarized in chat")
    assert "ANSA_TERMINAL_READY" not in body(screen)
    open_activity(screen)
    screen.send("s")
    until(screen, lambda frame: "Demo terminal" in frame and "ANSA_TERMINAL_READY" in body(screen),
          "Carbon renders live PTY output on the Shell tab")
    screen.send("a")
    until(screen, lambda frame: activity_open(screen) and "terminal_create" in frame, "return to recorded terminal operations")
    close_activity(screen)
    assert "ANSA_TERMINAL_READY" not in body(screen)
    local(screen, "/exit")
    result = screen.finish()
    assert result["exit"] == 0 and result["termios_restored"]
    assert session.with_name("closed-v1.json").is_file(), "clean host closed with a durable seal"
    resumed = start(screen.child.args[0], root, root / "home", cwd, argv_extra=["--session", session.parents[1].name])
    screen.additional_screens.append(("resumed", resumed))
    local(resumed, "/plan")
    resumed.send("SEALED_PLAN\r")
    until(resumed, lambda frame: completed(root, "SEALED_PLAN") and "OMH_TOOL_OK" in frame
          and "Plan" in resumed.vt.line(-2) and "Ctrl+C stop" not in resumed.vt.line(-2),
          "reopened Plan turn settled")
    local(resumed, "/plan")
    until(resumed, lambda frame: ready(resumed) and "Plan" not in resumed.vt.line(-2),
          "reopened conversation returned to Work")
    resumed.send("TERMINAL_DEMO\r")
    restarted_host = session.parents[1] / "terminal-host-v1-2"
    until(resumed, lambda frame: (restarted_host / "0001.json").is_file(),
          "reopened conversation can start a fresh shell")
    local(resumed, "/terminals Demo terminal")
    until(resumed, lambda frame: "ANSA_TERMINAL_READY" in body(resumed), "reopened named shell is live")
    escape(resumed)
    until(resumed, lambda _: activity_open(resumed), "named shell returns to Activity")
    close_activity(resumed)
    local(resumed, "/exit")
    resumed.result = resumed.finish()
    assert resumed.result["exit"] == 0 and resumed.result["termios_restored"]
    seal = restarted_host / "closed-v1.json"
    assert seal.is_file()
    # Model a shutdown interrupted between releasing the workspace lease and sealing the store.
    seal.unlink()
    recovered = start(screen.child.args[0], root, home, cwd,
                      argv_extra=["--session", session.parents[1].name])
    screen.additional_screens.append(("recovered-unsealed", recovered))
    recovered.send("TERMINAL_DEMO\r")
    fresh_host = session.parents[1] / "terminal-host-v1-3"
    until(recovered, lambda frame: (fresh_host / "0001.json").is_file()
          and "terminal_create · done" in frame, "same conversation opens a shell after lease release")
    assert (session.parents[1] / "terminal-retired-v1-2").is_file()
    local(recovered, "/exit")
    recovered.result = recovered.finish()
    assert recovered.result["exit"] == 0 and recovered.result["termios_restored"]
    assert (fresh_host / "closed-v1.json").is_file()
    live_terminal_default(screen, root, cwd)
    return "normal"


def seed_siwc(home):
    auth = home / ".ansa/auth"
    auth.mkdir(parents=True, mode=0o700)
    (home / ".ansa").chmod(0o700)
    identity = dict(version=1, host_id="synthetic-host", client_id="synthetic-client",
                    subject="synthetic-subject")
    credentials = dict(identity, scope="openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
                       session="synthetic-session", expires_at=4102444800, earliest_refresh_at=0,
                       refresh_pending=False, access_token="synthetic-access", refresh_token="synthetic-refresh",
                       nonce="synthetic-nonce")
    for filename, value in (("registration.json", identity), ("credentials.json", credentials)):
        path = auth / filename
        path.write_text(json.dumps(value))
        path.chmod(0o600)
    return auth


def live_terminal_default(screen, root, cwd):
    home = root / "live-home"
    auth = seed_siwc(home)

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(4)
        proxy = f"http://127.0.0.1:{listener.getsockname()[1]}"
        env = {key: proxy for key in ("http_proxy", "HTTP_PROXY", "https_proxy",
                                     "HTTPS_PROXY", "all_proxy", "ALL_PROXY")}
        env.update(no_proxy="", NO_PROXY="")
        options = ["--cwd", str(cwd), "--auth-dir", str(auth)]
        catalog = home / ".ansa/sessions"

        def launch(label, arguments):
            child = Pty(screen.child.args[0], root, home, cwd, "", True, size=(100, 32),
                        argv=[*options, *arguments], extra_env=env)
            child.vt = Terminal(100, 32)
            screen.additional_screens.append((label, child))
            return child

        for legacy_flag in (False, True):
            before = set(catalog.iterdir()) if catalog.exists() else set()
            child = launch(f"live-startup-{legacy_flag}", ["--native-terminals"] if legacy_flag else [])
            until(child, lambda _: ready(child), "ordinary Carbon startup with synthetic auth")
            local(child, "/exit")
            child.result = child.finish()
            assert child.result["exit"] == 0 and child.result["termios_restored"]
            session, = set(catalog.iterdir()) - before
            init, = session_cases.decode({p.name: p.read_bytes() for p in session.glob("part-*.log")})
            assert init["kind"] == "init", "idle Carbon submitted work"
            config = init["configuration"]
            tools = {tool["name"] for tool in config["tools"]["descriptors"]}
            assert "terminal_create" in tools and "run_command" not in tools
            instructions = config["epoch"]["instructions"]
            assert "Call terminal_list first" in instructions
            assert "lifetime_seconds=0 and idle_seconds=0" in instructions
        child = launch("live-restore", ["--session", session.name])
        until(child, lambda _: ready(child), "resume a managed conversation without flags")
        local(child, "/exit")
        child.result = child.finish()
        assert child.result["exit"] == 0 and child.result["termios_restored"]
        assert not select.select([listener], [], [], 0)[0], "provider connection during startup"


def file_mentions(screen, root, cwd):
    before = journals(root)
    folder = cwd / "mention samples"
    folder.mkdir()
    with (folder / "данные 1.docx").open("wb") as file:
        file.truncate(100 * 1024 * 1024)  # A sparse file proves selection does not inline its bytes.
    screen.send("Проверь @")
    until(screen, lambda frame: "mention samples/" in frame, "workspace paths at the cursor")
    screen.send("mention")
    screen.send(b"\t")
    until(screen, lambda frame: "данные 1.docx" in frame, "directory selection opens its children")
    screen.send(b"\r")
    expected = r"  › Проверь @mention\ samples/данные\ 1.docx"
    until(screen, lambda _: screen.vt.line(-4).rstrip() == expected and "данные 1.docx" not in body(screen),
          "file selection retains the surrounding draft")
    assert journals(root) == before
    prompt = expected.removeprefix("  › ") + " сейчас"
    screen.send("сейчас\r")
    until(screen, lambda _: completed(root, prompt), "submitted workspace reference")
    assert [event["text"] for event in records(root) if event["kind"] == "accepted"] == [prompt]
    shared = cwd.parent / "shared-notes"
    shared.mkdir()
    (shared / "notes.md").write_text("Outside the workspace")
    screen.send("Проверь @../shared-")
    until(screen, lambda frame: "shared-notes/" in frame, "relative parent paths at the cursor")
    screen.send(b"\t")
    until(screen, lambda frame: "notes.md" in body(screen), "parent directory selection opens its children")
    screen.send(b"\t")
    until(screen, lambda _: screen.vt.line(-4).rstrip() == "  › Проверь @../shared-notes/notes.md",
          "parent-relative path inserted in the draft")
    screen.send(b"\x15")
    screen.send("/exit\r")
    return "normal"


def completion_and_help(screen, root, cwd):
    before = journals(root)
    screen.send("/mo")
    until(screen, lambda frame: "/model" in body(screen) and "Tab/→ complete" in frame, "slash prefix suggestions")
    screen.send(b"\t")
    until(screen, lambda frame: screen.vt.line(-4) == "  › /model" and "Applies to future messages" not in frame, "Tab completes without dispatch")
    assert journals(root) == before
    screen.send(b"\r")
    until(screen, lambda frame: "Applies to future messages" in frame, "Enter opens the completed command")
    escape(screen)
    until(screen, lambda frame: "Applies to future messages" not in frame, "model menu closed before typing another prefix")
    screen.send("/")
    until(screen, lambda frame: "/model" in body(screen) and "/effort" in body(screen), "all command suggestions")
    screen.send(b"\x1b[B\x1b[C")
    until(screen, lambda frame: screen.vt.line(-4) == "  › /effort" and "Default" not in frame, "arrows choose and Right inserts only")
    assert journals(root) == before
    screen.send(b"\x15")
    screen.send(b"/exit" + b"\x1b[D" * 4 + b"\r")
    until(screen, lambda frame: screen.vt.line(-4) == "  › /model" and "Applies to future messages" not in frame,
          "Enter at a partial token inserts the selected command")
    assert journals(root) == before
    screen.send(b"\x15")
    screen.send("Проверь /mo потом")
    screen.send(b"\x1b[D" * len(" потом"))
    until(screen, lambda _: screen.vt.line(-4) == "  › Проверь /mo потом", "middle draft is visible")
    paint_quiet(screen)
    assert "/model" not in body(screen) and "Tab/→ complete" not in visible(screen)
    assert journals(root) == before
    screen.send(b"\x05\x15")
    screen.send("?")
    until(screen, lambda frame: "ANSA commands" in frame, "empty composer question mark opens help")
    paint_quiet(screen)
    command_rows = [match for row in range(screen.vt.rows)
                    if (match := re.match(r"^[\s─]*│(?:› |  )(/[a-z]+\+?)\s+(.*?)\s*│", screen.vt.line(row)))]
    labels = [row[1] for row in command_rows]
    expected = {"/model", "/effort", "/login", "/theme", "/files", "/agents", "/sessions",
                "/new", "/fork", "/btw", "/plan", "/copy", "/help", "/exit", "/autocompact",
                "/apply", "/orchestrate+", "/skills", "/mcp", "/hooks", "/steer"}
    assert set(labels) == expected and len(labels) == len(expected), "help does not give each command its own row"
    assert all(not re.search(r"\s{2,}/[a-z]+", row[2]) for row in command_rows), "help packed another command column into a row"
    assert not {"/run", "/pr"} & set(labels), "a removed command remains advertised"
    screen.send(b"\x1b[B\r")
    until(screen, lambda frame: screen.vt.line(-4) == "  › /effort" and "ANSA commands" not in frame, "help arrows select and Enter only inserts")
    assert journals(root) == before
    screen.send(b"\x15")
    local(screen, "/skills")
    until(screen, lambda frame: "No skills in this conversation" in frame, "empty skills picker")
    escape(screen)
    local(screen, "/mcp")
    until(screen, lambda frame: "No servers configured" in frame, "MCP configuration opened")
    escape(screen)
    local(screen, "/hooks")
    until(screen, lambda frame: "External JSONL adapter" in frame and "tool_started" in frame,
          "available external hooks opened")
    escape(screen)
    assert journals(root) == before
    screen.send(b"\x15")
    screen.send("text?")
    until(screen, lambda frame: screen.vt.line(-4) == "  › text?" and "ANSA commands" not in frame, "question mark inside text stays text")
    assert journals(root) == before
    screen.send(b"\x05\x15")
    # An ordinary whitespace delimiter is also valid for no-argument local
    # commands. It must never turn /exit or a mode switch into a model prompt.
    screen.send("/plan \r")
    until(screen, lambda frame: "Plan" in screen.vt.line(-2) and screen.vt.line(-4) == "  ›", "trailing-space /plan routed locally")
    screen.send("/plan \r")
    until(screen, lambda frame: "Plan" not in screen.vt.line(-2) and screen.vt.line(-4) == "  ›", "/plan returns to work")
    screen.send("/pr")
    until(screen, lambda frame: "Commands" not in frame and screen.vt.line(-4) == "  › /pr",
          "removed /pr is not suggested")
    screen.send(b" main\r")
    until(screen, lambda frame: "Ask the agent to open a pull request with gh" in frame,
          "obsolete /pr stays local without dispatch")
    assert journals(root) == before, "whitespace in local commands dispatched canonical user turns"
    screen.send("/exit \r")
    return "normal"


def new_resume_and_exit(screen, root, cwd):
    assert screen.vt.line(0) == "  ANSA" and screen.vt.line(1) == ""
    assert "ready" not in screen.vt.line(-2) and cwd.name in screen.vt.line(-2)
    local(screen, "/sessions")
    until(screen, lambda _: "No saved conversations" in popup_text(screen),
          "a new empty session is absent from history")
    escape(screen)
    prompt = "PREVIOUS_SESSION\n\n\n\nSECOND_PARAGRAPH"
    screen.send("\x1b[200~" + prompt + "\x1b[201~\r")
    until(screen, lambda frame: completed(root, prompt) and "OMH_TOOL_OK" in frame,
          "previous session committed")
    rows = [line.strip() for line in body(screen).splitlines()]
    first = rows.index("> PREVIOUS_SESSION")
    assert rows[first:first + 3] == ["> PREVIOUS_SESSION", "", "SECOND_PARAGRAPH"]
    previous, = [path for path in (root / "home/.ansa/sessions").iterdir() if path.is_dir()]
    local(screen, "/new")
    until(screen, lambda frame: ready(screen) and "PREVIOUS_SESSION" not in frame
          and sum(row["kind"] == "init" for row in records(root)) == 2, "new conversation with an empty transcript")
    assert sum(row["kind"] == "accepted" for row in records(root)) == 1
    empty_journal = journals(root)
    local(screen, "/new")
    until(screen, lambda frame: ready(screen) and "PREVIOUS_SESSION" not in frame,
          "repeated new stays on an empty conversation")
    local(screen, "/resume")
    until(screen, lambda frame: "Project sessions" in frame and "PREVIOUS_SESSION" in popup_text(screen),
          "resume opened saved sessions on an idle chat")
    assert "resume_not_available" not in visible(screen)
    assert "New conversation" not in popup_text(screen) and journals(root) == empty_journal
    escape(screen)
    until(screen, lambda frame: "Project sessions" not in frame, "session picker closed")
    before_search = journals(root)
    local(screen, "/sessions search previous_session")
    until(screen, lambda _: "Search project sessions" in popup_text(screen)
          and "PREVIOUS_SESSION" in popup_text(screen), "search found the original user message")
    screen.send(b"\r")
    until(screen, lambda _: "Saved conversation" in popup_text(screen)
          and "PREVIOUS_SESSION" in popup_text(screen), "source opened at the archived turn")
    escape(screen)
    until(screen, lambda _: "Saved conversation" not in popup_text(screen), "source reader closed")
    assert journals(root) == before_search, "search or source reading changed the session journal"
    incomplete = previous.parent / "incomplete_search_journal"
    incomplete.mkdir(mode=0o700)
    info = json.loads((previous / "info.json").read_text())
    info["id"] = incomplete.name
    (incomplete / "info.json").write_text(json.dumps(info))
    (incomplete / "info.json").chmod(0o600)
    local(screen, "/sessions search absent-search-marker")
    until(screen, lambda _: "Search incomplete" in popup_text(screen)
          and "some sessions unavailable" in popup_text(screen), "search reports missing journal with zero hits")
    escape(screen)
    until(screen, lambda _: "Search project sessions" not in popup_text(screen), "incomplete search closed")
    assert journals(root) == before_search, "search recovery wrote a journal part"
    local(screen, f"/resume {previous.name}")
    until(screen, lambda frame: "PREVIOUS_SESSION" in screen.vt.line(1), "resume with an ID reopened that conversation")
    screen.send("Черновик Ж界")
    until(screen, lambda frame: screen.vt.line(-4) == "  › Черновик Ж界", "draft before interrupt")
    screen.send(b"\x03")
    until(screen, lambda frame: screen.vt.line(-4) == "  ›", "interrupt clears the draft")
    assert "again to exit" not in visible(screen)
    local(screen, "/status")
    until(screen, lambda frame: "ansa: completed" in frame, "explicit status before exit")
    screen.send(b"\x03")
    until(screen, lambda frame: "Press Ctrl+C again to exit" in screen.vt.line(-1), "first empty interrupt confirms exit")
    screen.send("x")
    until(screen, lambda frame: screen.vt.line(-4) == "  › x" and "again to exit" not in frame,
          "typing disarms exit")
    screen.send(b"\x03")
    until(screen, lambda frame: screen.vt.line(-4) == "  ›", "draft cleared after disarming")
    screen.send(b"\x03")
    until(screen, lambda frame: "Press Ctrl+C again to exit" in screen.vt.line(-1), "exit armed again")
    screen.send(b"\x03")
    return "normal"


def model_effort_pair(screen, root, cwd):
    before = journals(root)
    local(screen, "/model")
    until(screen, lambda frame: "Applies to future messages" in frame and "Enter choose effort" in frame, "model selection stage")
    screen.send(b"\r")
    until(screen, lambda frame: "Default" in frame and "Enter apply" in frame, "effort selection follows model")
    assert journals(root) == before, "choosing a model committed before effort confirmation"
    escape(screen)
    until(screen, lambda frame: "Enter choose effort" in frame, "effort Esc returns to model list")
    escape(screen)
    assert journals(root) == before, "cancelling the staged pair wrote runtime state"
    until(screen, lambda frame: "Enter choose effort" not in frame, "model picker cancelled before reopening")
    local(screen, "/model")
    until(screen, lambda frame: "Enter choose effort" in frame, "cached model picker reopens")
    screen.send(b"\r")
    until(screen, lambda frame: "Enter apply" in frame, "pair ready to apply")
    screen.send(b"\r")
    until(screen, lambda frame: sum(row["kind"] == "generation_selected" for row in records(root)) == 1 and ready(screen), "single durable combined selection")
    events = records(root)
    selected = [row for row in events if row["kind"] == "generation_selected"]
    assert len(selected) == 1 and selected[0]["effort"] is None
    assert not any(row["kind"] in {"accepted", "response", "intent"} for row in events), "model selection dispatched generation or tools"
    home = root / "home"
    initial, = (home / ".ansa/sessions").iterdir()
    local(screen, "/exit")
    assert screen.finish()["exit"] == 0

    override = "fixture-other-model"
    (home / ".ansa/config.json").write_text(json.dumps({"schema_version": 1, "model": override}))
    restarted = start(screen.child.args[0], root, home, cwd)
    screen.additional_screens = [("saved-model", restarted)]
    local(restarted, "/exit")
    restarted.result = restarted.finish()
    assert restarted.result["exit"] == 0

    explicit = start(screen.child.args[0], root, home, cwd, argv_extra=["--model", override], model=override)
    screen.additional_screens.append(("explicit-model", explicit))
    local(explicit, f"/sessions {initial.name}")
    until(explicit, lambda frame: ready(explicit), "resumed session uses its own saved model")
    explicit.send("MODEL_INHERITANCE_FIXTURE\r")
    until(explicit, lambda _: completed(root, "MODEL_INHERITANCE_FIXTURE"),
          "create a turn before opening a distinct conversation")
    previous = set((home / ".ansa/sessions").iterdir())
    local(explicit, "/new")
    until(explicit, lambda frame: ready(explicit)
          and sum(row["kind"] == "init" for row in records(root)) == 4,
          "new conversation inherits the foreground model")
    created, = set((home / ".ansa/sessions").iterdir()) - previous
    init, = session_cases.decode({path.name: path.read_bytes() for path in created.glob("part-*.log")})
    assert init["configuration"]["binding"]["requested_model"] == selected[0]["model"]
    local(explicit, "/exit")
    explicit.result = explicit.finish()
    assert explicit.result["exit"] == 0
    return "normal"


def plan_agent_inherits(screen, root, cwd):
    parent, child = "PLAN_PARENT", "PLAN_AGENT"
    screen.send(parent + "\r")
    until(screen, lambda frame: completed(root, parent) and ready(screen)
          and "OMH_TOOL_OK:OMH_FIXED_VALUE_42" in frame, "parent reply rendered")
    local(screen, "/plan")
    until(screen, lambda frame: "Plan" in screen.vt.line(-2), "parent entered plan")
    before = records(root)
    local(screen, "/propose Запусти субагента: подготовка")
    until(screen, lambda frame: "Refine" in frame, "cancel preview")
    escape(screen)
    screen.send(b"\t")
    until(screen, lambda frame: "Orchestrate" in screen.vt.line(-2), "third Tab mode")
    local(screen, "/propose ORCHESTRATION_MANUAL_CHECKS_FIXTURE")
    until(screen, lambda frame: "Manual checks are due after" in frame and "[Start]" in frame,
          "manual checks allow Start while still disclosing the later acceptance")
    escape(screen)
    local(screen, "/propose ORCHESTRATION_LONG_PLAN_FIXTURE")
    until(screen, lambda frame: "Проверить перенос длинного плана" in frame, "long proposal")
    assert "VISIBLE_END_OF_STEP" not in visible(screen)
    screen.send(b"\x1b[6~")
    until(screen, lambda frame: "VISIBLE_END_OF_STEP" in frame, "full step accessible before approval")
    paint_quiet(screen)
    word = "VISIBLE_END_OF_STEP"
    row = next(row for row in range(screen.vt.rows) if word in screen.vt.line(row))
    column = screen.vt.line(row).index(word)
    before_copy = journals(root)
    at = len(screen.raw)
    mouse(screen, 0, column, row)
    mouse(screen, 32, column + len(word) - 1, row)
    mouse(screen, 0, column + len(word) - 1, row, release=True)
    assert copied(screen, at) == word, "drag selects text in the plan and copies on release"
    assert journals(root) == before_copy
    escape(screen)
    after_preview = records(root)
    assert len(journals(root)) == 1, "drafting a plan created a separate session"
    assert [row for row in after_preview if row["kind"] == "outcome"] == [
        row for row in before if row["kind"] == "outcome"
    ], "preview, scroll or cancel dispatched a tool"
    drafts = [row for row in after_preview if row.get("draft")]
    assert len(drafts) == 3 and drafts[0]["mode"] == "plan"
    assert all(not row["next"]["tools"]["descriptors"] for row in drafts)
    assert any(item.get("content") == parent for item in drafts[0]["next"]["input"])

    approve_helpers(screen, "Запусти субагента: " + child)
    accepted = [row for row in records(root) if row['kind'] == 'accepted']
    helpers = [row for row in accepted if row['command'] == 'assignment']
    assert len(helpers) == 2 and all(row['mode'] == 'plan' for row in helpers)
    assert sum(row.get('handoff') is True for row in accepted) == 1


def session_agent_titles_restart(screen, root, cwd):
    parent = "PARENT_TITLE " + "context " * 2800 + "EARLIEST_CONTEXT_END"
    screen.send("\x1b[200~" + parent + "\x1b[201~\r")
    until(screen, lambda frame: completed(root, parent) and ready(screen) and "OMH_TOOL_OK" in frame
          and "Ctrl+C stop" not in screen.vt.line(-2), "parent turn settled and title committed")
    screen.send(b"\t\t")
    until(screen, lambda frame: "Orchestrate" in screen.vt.line(-2), "third Tab mode")
    local(screen, "/propose Почему отчёт иногда пустой?")
    until(screen, lambda frame: "Refine" in frame, "plan from a vague request")
    before_refine = journals(root)
    screen.send(b"\x1b[B\r")
    until(screen, lambda frame: "Enter a clarification" in frame, "refinement returned to composer")
    assert journals(root) == before_refine, "refinement launched a helper"
    approve_helpers(screen, "Проверить формат входных данных", refinement=True)
    open_helper(screen)
    escape(screen)
    until(screen, lambda frame: "PARENT_TITLE" in screen.vt.line(1) and not helper_title(screen.vt.line(1)), "agent returned to root conversation")
    until(screen, lambda frame: agents_open(screen) and "Найти файлы" in frame
          and "Проверить, достаточно" in frame, "Esc restores both completed helpers")
    assert not re.search(r"\bs_\d+_", screen.vt.line(1)), "agent breadcrumb displays an ID instead of a title"
    escape(screen)
    until(screen, lambda _: not agents_open(screen) and not helper_title(screen.vt.line(1)),
          "Agent list closed before session command")
    local(screen, "/sessions")
    until(screen, lambda frame: "Project sessions" in frame and "Choose a conversation" in frame and "PARENT_TITLE" in frame, "human-readable root session picker")
    assert not helper_title(popup_text(screen)), "agents leaked into conversation picker"
    escape(screen)
    until(screen, lambda frame: "Project sessions" not in frame and "PARENT_TITLE" in screen.vt.line(1), "session picker closed before exit")
    parent_id = next(json.loads((directory / "info.json").read_text())["id"]
                     for directory in (root / "home/.ansa/sessions").iterdir()
                     if any(event["kind"] == "accepted" and event["text"] == parent
                            for event in session_cases.decode({part.name: part.read_bytes() for part in directory.glob("part-*.log")})))
    before = journals(root)
    local(screen, "/exit")
    result = screen.finish()
    assert result["exit"] == 0 and result["termios_restored"] and result["flags_restored"], result
    restarted = start(screen.child.args[0], root, root / "home", cwd, argv_extra=["--session", parent_id])
    screen.additional_screens = [("restart", restarted)]
    until(restarted, lambda frame: "PARENT_TITLE" in restarted.vt.line(1) and ready(restarted), "saved parent title restored")
    local(restarted, "/agents")
    until(restarted, lambda frame: agents_open(restarted) and "Найти файлы" in frame
          and "Проверить, достаточно" in frame, "completed agent cards rebuilt from journals")
    assert "· Done" in visible(restarted), "restarted completed agents lost their observed status"
    assert not re.search(r"\bs_\d+_", restarted.vt.line(1)) and journals(root) == before
    escape(restarted)
    until(restarted, lambda frame: not agents_open(restarted) and "Agent transcript" not in frame,
          "focus returned to conversation")
    followup = "Use the previous proposed plan in this conversation"
    restarted.send(followup)
    until(restarted, lambda _: restarted.vt.line(-4) == "  › " + followup,
          "complete follow-up draft after leaving the Agents pane")
    restarted.send(b"\r")
    until(restarted, lambda frame: completed(root, followup) and ready(restarted),
          "ordinary Work turn uses the saved conversation after restart")
    accepted = [row for row in records(root) if row["kind"] == "accepted"]
    drafts = [row for row in accepted if row.get("draft")]
    assert len(drafts) == 2 and all(
        any(item.get("content") == parent for item in row["next"]["input"])
        for row in drafts
    ), "drafts lost the original long message"
    assert drafts[-1]["text"] == "Проверить формат входных данных"
    native_plan = lambda item: item.get("role") == "assistant" and "Разобрать запрос" in str(item.get("content"))
    assert any(map(native_plan, drafts[-1]["next"]["input"])), "refinement omitted the prior plan"
    last, = [row for row in accepted if row["text"] == followup]
    history = last["next"]["input"]
    assert sum(map(native_plan, history)) == 2 and any(
        "Сводка готова" in str(item.get("content")) for item in history if item.get("role") == "assistant"
    ), "ordinary Work lost the proposed plans or the synthesis"
    restarted.result = restarted.finish(signal.SIGTERM)
    assert restarted.result["exit"] == 143 and restarted.result["termios_restored"] and restarted.result["flags_restored"], restarted.result
    return "normal"


def async_agent_steering(screen, root, cwd):
    (cwd / "first.txt").write_text("FIRST_CONTENT\n")
    (cwd / "second.txt").write_text("SECOND_CONTENT\n")
    hold = cwd / "hold-child-response"
    hold.touch()
    local(screen, "/orchestrate ASYNC_AGENT_FIXTURE")
    until(screen, lambda frame: "LEAD_SAW_FIRST_RESULT" in frame,
          "lead saw the public update and file result before the helper finished", timeout=12)
    sessions = root / "home/.ansa/sessions"
    child, = [path for path in sessions.iterdir()
              if json.loads((path / "info.json").read_text()).get("kind") == "agent"]
    agent = child.name
    def child_records():
        return session_cases.decode({p.name: p.read_bytes() for p in child.glob("part-*.log")})
    assert not any(event["kind"] == "done" for event in child_records())
    assert f"/steer {agent}" in visible(screen)
    screen.send("What is the helper doing?\r")
    until(screen, lambda frame: "WAIT_SIDE_REPLY" in frame, "lead replies while agent_status waits")
    assert not any(event["kind"] == "done" for event in child_records())
    local(screen, "/steer unknown-agent Read second.txt now.")
    until(screen, lambda frame: "not running in this conversation" in frame, "foreign helper ID rejected")
    screen.send(b"\x15")
    local(screen, f"/steer {agent} Read second.txt now.")
    until(screen, lambda frame: f"Queued for {agent}" in frame, "main chat shows durable enqueue")
    assert [e["text"] for e in child_records() if e["kind"] == "queued"] == [
        "Keep the first file unchanged.", "Read second.txt now."]
    hold.unlink()
    until(screen, lambda frame: f"Request sent to {agent}" in frame, "main chat shows delivery")
    until(screen, lambda frame: "LEAD_CONFIRMED_STEERED_RESULT" in frame and completed(root, "ASYNC_AGENT_FIXTURE"),
          "lead receives the same helper's terminal report", timeout=12)
    events = child_records()
    accepted, = [e for e in events if e["kind"] == "accepted"]
    delivered, = [i for i,e in enumerate(events) if e["kind"] == "steered"]
    assert events[delivered]["turn"] == accepted["turn"]
    assert all(e["target"] == accepted["request"] for e in events if e["kind"] == "queued")
    user = [i.get("content") for i in events[delivered]["next"]["input"] if i.get("role") == "user"]
    assert user[-2:] == ["Keep the first file unchanged.", "Read second.txt now."]
    reads = [(i,e["invocation"]["arguments"]["path"]) for i,e in enumerate(events) if e["kind"] == "intent"]
    assert [path for _,path in reads] == ["first.txt", "second.txt"] and reads[0][0] < delivered < reads[1][0]
    local(screen, f"/steer {agent} Already finished")
    until(screen, lambda frame: "not running in this conversation" in frame, "completed helper stays finished")
    screen.send(b"\x15")
    assert len([e for e in child_records() if e["kind"] == "queued"]) == 2
    parent = json.loads((child / "info.json").read_text())["parent"]
    local(screen, "/exit")
    assert screen.finish()["exit"] == 0
    restored = start(screen.child.args[0], root, root / "home", cwd, argv_extra=("--session", parent))
    screen.additional_screens = [("archived-helper", restored)]
    local(restored, f"/orchestrate ASYNC_AGENT_REOPEN {agent}")
    until(restored, lambda frame: "ARCHIVED_AGENT_CONFIRMED" in frame,
          "agent_status reads the saved report by ID after restart")
    assert len(list(sessions.iterdir())) == 2 and events == child_records()
    local(restored, "/exit")
    assert restored.finish()["exit"] == 0
    return "normal"


def async_agent_lifecycle(screen, root, cwd, scenario):
    (cwd / "first.txt").write_text("FIRST_CONTENT\n")
    (cwd / "hold-child-response").touch()
    (cwd / "hold-parent-response").touch()
    prompt = {"early-final": "ASYNC_AGENT_EARLY_FINAL", "pause": "ASYNC_AGENT_FAILURE"}.get(scenario, "ASYNC_AGENT_HOLD")
    local(screen, f"/orchestrate {prompt}")
    until(screen, lambda _: (cwd / "child-received-first-result").exists(), "helper is inside a held response")
    sessions = root / "home/.ansa/sessions"
    child, = [path for path in sessions.iterdir() if json.loads((path / "info.json").read_text()).get("kind") == "agent"]
    parent = sessions / json.loads((child / "info.json").read_text())["parent"]
    def events(path):
        return session_cases.decode({part.name: part.read_bytes() for part in path.glob("part-*.log")})
    if scenario in ("early-final", "pause"):
        before = "pause" if scenario == "pause" else "response"
        until(screen, lambda _: any(row["kind"] == before and (before == "pause"
              or "LEAD_EARLY_FINAL" in str(row)) for row in events(parent)), "lead tried to stop")
        assert not any(row["kind"] in ("cancel", "pause", "done") for row in events(child))
        (cwd / "finish-held-helper").touch()
        (cwd / "hold-child-response").unlink()
        until(screen, lambda _: any(row["kind"] == "done" for row in events(child)), "helper finished")
        if scenario == "pause":
            screen.send(b"\r")
        until(screen, lambda frame: "LEAD_INCORPORATED_FINISHED_FIRST" in frame
              and any(row["kind"] == "done" for row in events(parent)), "parent synthesized helper report")
        handoffs = [row for row in events(parent) if row["kind"] == "helper_reports"]
        assert len(handoffs) == 1 and handoffs[0]["reports"][0]["agent_id"] == child.name
        assert len([row for row in events(child) if row["kind"] == "intent"]) == 1
        local(screen, "/exit")
        return "normal"
    if scenario == "cancel":
        screen.send(b"\x03")
    if scenario == "exit":
        assert screen.finish(signal.SIGTERM)["exit"] == 143
    else:
        terminal = {"early-final":"done", "pause":"pause", "cancel":"cancel"}[scenario]
        until(screen, lambda _: any(row["kind"] == terminal for row in events(parent)),
              f"parent records {terminal} after the active helper settles")
    rows = events(child)
    assert any(row["kind"] in ("cancel", "pause") for row in rows), rows[-1]["kind"]
    assert [row["invocation"]["arguments"]["path"] for row in rows if row["kind"] == "intent"] == ["first.txt"]
    return "signal"


def orchestration_direct(screen, root, cwd):
    message = "ORCHESTRATION_DIRECT_FIXTURE"
    title = "Direct fixture report edit"
    report = cwd / "report.txt"
    report.write_text("before fixture\n")
    screen.send("TERMINAL_DEMO\r")
    until(screen, lambda frame: completed(root, "TERMINAL_DEMO") and "Demo terminal opened" in frame
          and ready(screen) and "Ctrl+C stop" not in screen.vt.line(-2),
          "lead opened its workspace shell and the composer is ready")
    local(screen, "/orchestrate " + message)
    note = "I will ask a helper to work on this task."
    until(screen, lambda frame: note in frame and title in frame and "Agent gpt-" in frame and "/agents" in frame,
          "lead commentary, active helper, assignment and details shortcut in the main chat")
    assert not agents_open(screen)
    local(screen, "/retry")
    until(screen, lambda _: "This request is running" in screen.vt.line(-1),
          "retry identifies the running lead")
    question = "DIRECT_SIDE_QUESTION"
    answer = "DIRECT_SIDE_ANSWER"
    screen.send(question + "\r")
    until(screen, lambda frame: answer in frame and "Agent gpt-" in frame,
          "the lead answers a question while the same helper is running")
    until(screen, lambda frame: completed(root, message) and "DIRECT_LEAD_COMPLETED" in frame,
          "the lead continues from the helper result")
    assert visible(screen).count(note) == 1 and "Agent done" in visible(screen)
    local(screen, "/agents")
    until(screen, lambda _: agents_open(screen), "Agents panel opened")
    until(screen, lambda frame: title in frame and "· Done" in frame and "Running" not in frame,
          "the Agents panel shows the archived helper as done")
    frame = visible(screen)
    assert "[Start]" not in frame and "Refine" not in frame
    assert report.read_text() == "after fixture\n"
    assert not (root / "home/.ansa/orchestration").exists()
    rows = records(root)
    accepted, = [row for row in rows if row["kind"] == "accepted" and row["text"] == message]
    assert accepted["mode"] == "basic" and accepted["orchestration_lead"] and not accepted.get("draft")
    for turn in (row for row in rows if row["kind"] == "accepted"):
        assert int(turn["tool_budget_version"].lexeme) == 2
        assert (int(turn["round_limit"].lexeme), int(turn["call_limit"].lexeme)) == (0, 0)
    intent, = [row["invocation"] for row in rows if row["kind"] == "intent"
               and row["invocation"]["name"] == "delegate_task"]
    outcome_index, outcome = next((index, row["result"]) for index, row in enumerate(rows)
                                  if row["kind"] == "outcome"
                                  and row["result"]["operation"] == intent["operation"])
    assert outcome["dispatched"] and json.loads(outcome["output"])["status"] == "completed"

    def assistant_text(items):
        return [part["text"] for item in items if item.get("role") == "assistant"
                for part in item["content"] if part["type"] == "output_text"]

    side, = [(index, row) for index, row in enumerate(rows) if row["kind"] == "side_reply"]
    steered, = [(index, row) for index, row in enumerate(rows) if row["kind"] == "steered"]
    assert side[0] < outcome_index < steered[0]
    assert assistant_text(side[1]["response"]["items"]) == [answer]
    native = steered[1]["next"]["input"]
    assert sum(item.get("role") == "user" and item.get("content") == question for item in native) == 1
    assert assistant_text(native).count(answer) == 1
    assert len(list((root / "home/.ansa/sessions").iterdir())) == 2
    paint_quiet(screen)
    row = next(row for row in range(screen.vt.rows) if "Implementation" in screen.vt.line(row))
    click(screen, screen.vt.line(row).rindex("Implementation"), row)
    until(screen, lambda frame: "Agent transcript" in frame and "Синтетический результат" in frame,
          "archived helper opens the same transcript")
    screen.send(b"t")
    until(screen, lambda frame: "after fixture" in frame and "Tab → chat" in screen.vt.line(-2),
          "click focuses the transcript and tool data is readable")
    tail = body(screen)
    screen.send(b"k")
    until(screen, lambda _: body(screen) != tail, "k scrolls the transcript up")
    screen.send(b"j")
    until(screen, lambda _: body(screen) == tail, "j scrolls back without editing the draft")

    escape(screen)
    until(screen, lambda _: agents_open(screen), "return to agent list")
    escape(screen)
    until(screen, lambda _: not agents_open(screen), "return to lead")
    report.write_text("before fixture\n")
    local(screen, "/orchestrate " + message)
    until(screen, lambda _: len(list((root / "home/.ansa/sessions").iterdir())) == 3,
          "the second delegation has its own session")
    local(screen, "/agents")
    until(screen, lambda _: "2 runs" in activity_body(screen) and "Running" in activity_body(screen),
          "running and saved assignments share one role and model")
    until(screen, lambda _: activity_body(screen).count("· Done") == 2 and "2 runs" in activity_body(screen),
          "both assignments remain visible when the second one finishes")
    local(screen, "/exit")
    assert screen.finish()["exit"] == 0
    restored = start(screen.child.args[0], root, root / "home", cwd, argv_extra=["--continue"])
    screen.additional_screens = [("restored-agents", restored)]
    local(restored, "/agents")
    until(restored, lambda _: "2 runs" in activity_body(restored)
          and all(f"{number}  · Done" in activity_body(restored) for number in ("01", "02")),
          "restored sessions keep separate numbered runs in one group")
    local(restored, "/exit")
    assert restored.finish()["exit"] == 0
    return "normal"


def orchestration_whitespace_repair(screen, root, cwd):
    def git(*args, path=cwd):
        return subprocess.check_output(["git", *args], cwd=path, text=True)

    git("init", "-q")
    (cwd / "report.txt").write_text("before fixture \n")
    git("add", "report.txt")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@localhost", "commit", "-qm", "fixture")
    (cwd / "linked-report").symlink_to("report.txt")
    local(screen, "/propose ORCHESTRATION_WRITE_FIXTURE")
    until(screen, lambda frame: "Start" in frame and "Refine" in frame, "reviewable plan")
    screen.send(b"\r")
    until(screen, lambda frame: "ansa-result готова" in frame, "repaired and released the same run", timeout=20)
    checkout, = (root / "home/.ansa/orchestration").glob("*/*/checkout")
    first = (checkout.parent / "candidate-0").read_text()
    repaired = (checkout.parent / "candidate-1").read_text()
    assert first != repaired == git("rev-parse", "ansa-result", path=checkout).strip()
    assert git("show", first + ":report.txt", path=checkout) == "after fixture \n"
    assert git("show", repaired + ":report.txt", path=checkout) == "after fixture\n"
    assert git("ls-tree", repaired, "linked-report", path=checkout).startswith("120000 blob ")
    assert (cwd / "report.txt").read_text() == "before fixture \n"
    local(screen, "/exit")
    return "normal"


def orchestration_candidate(screen, root, cwd):
    def git(*args, path=cwd):
        return subprocess.check_output(["git", *args], cwd=path, text=True)

    git("init", "-q")
    report = cwd / "report.txt"
    report.write_text("committed version\n")
    check_marker = root / "check-ran"
    check = cwd / "check.sh"
    check.write_text(f'#!/bin/sh\nset -eu\ngrep -qx "after fixture" report.txt\nprintf x >> "{check_marker}"\nprintf "fixture-check-output\\n"\n')
    check.chmod(0o700)
    git("add", "report.txt", "check.sh")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@localhost", "commit", "-qm", "fixture")
    original = git("rev-parse", "HEAD").strip()
    report.write_text("before fixture\n")
    before = git("status", "--short")
    screen.send(b"\t\t")
    until(screen, lambda frame: "Orchestrate" in screen.vt.line(-2), "writer plan mode")
    local(screen, "/propose ORCHESTRATION_COMMAND_FIXTURE")
    until(screen, lambda frame: "Independent review" in frame or "independent review" in frame,
          "plan discloses verification and fixes")
    assert not (home := root / "home/.ansa/orchestration").exists()
    assert "./check.sh" in visible(screen) and not check_marker.exists()
    screen.send(b"\r")
    until(screen, lambda frame: "ansa-result готова" in frame, "candidate synthesis in the chat", timeout=15)
    assert all(label not in body(screen) for label in ("Verified changes", "Approved plan", "report.txt · +1 −1", "./check.sh · passed"))
    open_activity(screen)
    until(screen, lambda frame: "report.txt · +1 −1" in frame, "verified candidate in Activity")
    select_result(screen, "report.txt · +1 −1")
    screen.send(b"\r")
    until(screen, lambda frame: "Verified changes" in frame and "after fixture" in frame,
          "reviewed isolated candidate and diff")
    checkout, = home.glob("*/*/checkout")
    release = json.loads((checkout.parent / "release.json").read_text())
    assert release["candidate"] == git("rev-parse", "ansa-result", path=checkout).strip()
    assert git("rev-parse", "HEAD").strip() == original
    assert git("show", "ansa-result:report.txt", path=checkout) == "after fixture\n"
    assert report.read_text() == "before fixture\n"
    assert git("show", ":report.txt") == "committed version\n"
    assert git("status", "--short") == before
    assert check_marker.read_text() == "x"
    assert "project snapshot → ansa-result" in visible(screen)
    for cols, rows in [(80, 24), (120, 36)]:
        screen.resize(cols, rows)
        screen.vt = Terminal(cols, rows)
        until(screen, lambda frame: "report.txt · +1 −1" in frame, "candidate diff at terminal size")
        screen.send(b"f")
        until(screen, lambda frame: screen.vt.line(4).startswith("report.txt · +1 −1")
              and "after fixture" in frame, "wide diff with its actual comparison base")
        screen.send(b"f")
    screen.resize(100, 32)
    screen.vt = Terminal(100, 32)
    until(screen, lambda frame: "report.txt · +1 −1" in frame, "diff restored after resize")
    escape(screen)

    def candidate_excerpt(frame):
        rows = frame.splitlines()
        headings = [index for index, row in enumerate(rows) if "report.txt · +1 −1" in row]
        if len(headings) != 1 or headings[0] + 2 >= len(rows):
            return False
        start = headings[0]
        return ("- before fixture" in rows[start + 1]
                and "+ after fixture" in rows[start + 2])

    until(screen, candidate_excerpt, "Activity shows the actual change once below its summary")
    close_activity(screen)
    screen.send("review draft")
    until(screen, lambda _: "review draft" in screen.vt.line(-4), "draft in the chat")
    open_activity(screen)
    until(screen, lambda frame: "./check.sh · passed" in frame, "confirmed command in Activity")
    select_result(screen, "./check.sh · passed")
    screen.send(b"\r")
    until(screen, lambda frame: "fixture-check-output" in frame, "show actual command output")
    escape(screen)
    until(screen, lambda frame: "› ./check.sh · passed" in frame and "review draft" in screen.vt.line(-4),
          "same keyboard result and draft after Esc")
    close_activity(screen)
    screen.send(b"\x03")
    results = [event for event in records(root) if event["kind"] == "outcome"]
    assert len(results) == 2, "edit and independent diff review should each use a native tool"
    run = checkout.parent
    parent_id = run.parent.name
    until(screen, lambda frame: (run / "summary-admitted").is_file(), "durable parent handoff receipt")
    before_journals = journals(root)
    frozen = git("rev-parse", "ansa-result", path=checkout)
    local(screen, "/exit")
    result = screen.finish()
    assert result["exit"] == 0 and result["termios_restored"], result
    # Lose only the coordinator's derived acknowledgement. Native outcomes,
    # candidate identity and parent acceptance remain durable.
    (run / "summary-admitted").unlink()
    pending = run / "summary-admitted.pending"
    pending.touch()
    pending.chmod(0o600)
    restarted = start(screen.child.args[0], root, root / "home", cwd, argv_extra=["--session", parent_id])
    screen.additional_screens = [("restart", restarted)]
    assert "Approved plan" not in body(restarted)
    open_activity(restarted)
    until(restarted, lambda frame: "Approved plan" in frame, "plan link after restart")
    select_result(restarted, "Approved plan")
    restarted.send(b"\r")
    until(restarted, lambda frame: "Original request" in frame, "original question from approved run ledger")
    escape(restarted)
    until(restarted, lambda frame: activity_open(restarted) and "./check.sh · passed" in frame, "verified checks recovered from their receipts")
    select_result(restarted, "./check.sh · passed")
    restarted.send(b"\r")
    until(restarted, lambda frame: "fixture-check-output" in frame, "verified command output after restarting")
    escape(restarted)
    until(restarted, lambda _: activity_open(restarted), "restored output returns to Activity")
    close_activity(restarted)
    local(restarted, "/sessions")
    until(restarted, lambda frame: "Resume orchestration" in frame, "explicit continuation from original ledgers")
    restarted.send(b"\r")
    until(restarted, lambda frame: (run / "summary-admitted").is_file(), "restored durable handoff receipt", timeout=15)
    assert "Verified changes" not in body(restarted)
    open_activity(restarted)
    until(restarted, lambda frame: "report.txt · +1 −1" in frame, "reconciled exact original candidate")
    select_result(restarted, "report.txt · +1 −1")
    restarted.send(b"\r")
    until(restarted, lambda frame: "Verified changes" in frame and "after fixture" in frame, "reconciled candidate diff")
    assert git("rev-parse", "ansa-result", path=checkout) == frozen
    assert check_marker.read_text() == "x", "recovery ran the completed command again"
    assert journals(root) == before_journals, "reconciliation executed a second tool or repeated the handoff"
    escape(restarted)
    if activity_open(restarted):
        close_activity(restarted)
    until(restarted, lambda _: "Tab mode" in restarted.vt.line(-2)
          and "Ctrl+C stop" not in restarted.vt.line(-2), "composer ready for a manual-check plan")
    local(restarted, "/propose ORCHESTRATION_MANUAL_CHECKS_FIXTURE")
    until(restarted, lambda frame: "[Start]" in frame and "Manual checks are due after" in frame,
          "the manual-check plan is actionable")
    restarted.send(b"\r")
    until(restarted, lambda frame: "Рабочая копия ждёт ручной проверки" in frame,
          "execution reaches a candidate with manual checks pending", timeout=15)
    manual_run, = (path.parent for path in home.glob("*/*/manual-candidate.json"))
    manual = json.loads((manual_run / "manual-candidate.json").read_text())
    sha = manual["candidate"]
    assert not (manual_run / "release.json").exists()
    manual_checkout = manual_run / "checkout"
    assert not git("branch", "--list", "ansa-result", path=manual_checkout).strip()
    assert (manual_run / "verification-0/checkout/report.txt").read_text() == "after fixture\n"
    assert check_marker.read_text() == "xx", "executable verification ran once for each candidate"
    until(restarted, lambda _: "Tab mode" in restarted.vt.line(-2)
          and "Ctrl+C stop" not in restarted.vt.line(-2), "foreground finished pending-candidate summary")
    local(restarted, f"/accept {manual_run.name} {'0' * len(sha)}")
    until(restarted, lambda frame: "manual_checks_candidate_mismatch" in frame, "reject another commit")
    assert not (manual_run / "release.json").exists()
    open_activity(restarted)

    def confirm_checks(keys=b"\r"):
        select_result(restarted, "Confirm checks")
        restarted.send(keys)
        until(restarted, lambda frame: "Confirm manual checks" in frame and sha in popup_text(restarted),
              "confirmation shows the candidate from Activity")

    confirm_checks(b"\r\r")
    assert not (manual_run / "release.json").exists(), "buffered Enter approved an unseen candidate"
    narrow = len(sha) + 6
    restarted.resize(narrow, 18)
    restarted.vt = Terminal(narrow, 18)
    until(restarted, lambda frame: "Confirm manual checks" in frame and sha not in frame,
          "confirmation commit is clipped in the narrow terminal")
    restarted.send(b"\r")
    until(restarted, lambda frame: "Enlarge the terminal" in frame, "confirmation requires the full commit")
    assert not (manual_run / "release.json").exists()
    restarted.resize(100, 32)
    restarted.vt = Terminal(100, 32)
    until(restarted, lambda _: sha in popup_text(restarted), "full commit appears after resize")
    escape(restarted)
    assert not (manual_run / "release.json").exists()
    manual_report = manual_run / "verification-0/checkout/report.txt"
    manual_report.write_text("different snapshot\n")
    confirm_checks()
    restarted.send(b"\r")
    until(restarted, lambda frame: "candidate_view_changed" in frame, "reject an altered verification snapshot")
    assert not (manual_run / "release.json").exists()
    manual_report.write_text("after fixture\n")
    saved_view = manual_run / "saved-verification-0"
    (manual_run / "verification-0").rename(saved_view)
    confirm_checks()
    restarted.send(b"\r")
    until(restarted, lambda frame: "candidate_view_missing" in frame, "reject a missing verification snapshot")
    assert not (manual_run / "verification-0").exists()
    saved_view.rename(manual_run / "verification-0")
    confirm_checks()
    restarted.send(b"\r")
    until(restarted, lambda frame: "Manual checks recorded" in frame
          and (manual_run / "release.json").exists(), "explicit approval releases the exact reviewed commit")
    assert json.loads((manual_run / "release.json").read_text())["candidate"] == sha
    assert git("rev-parse", "ansa-result", path=manual_checkout).strip() == sha
    assert report.read_text() == "before fixture\n"
    assert check_marker.read_text() == "xx", "manual approval reused the check receipt"
    restarted.result = restarted.finish(signal.SIGTERM)
    assert restarted.result["exit"] == 143 and restarted.result["termios_restored"], restarted.result
    return "normal"


def orchestration_review_resume(screen, root, cwd, more_segments=False):
    def git(*args, path=cwd):
        return subprocess.check_output(["git", *args], cwd=path, text=True).strip()

    def reviewer_records():
        for directory in (root / "home/.ansa/sessions").iterdir():
            rows = session_cases.decode({path.name: path.read_bytes()
                                         for path in directory.glob("part-*.log")})
            if any(row["kind"] == "accepted" and
                   row["text"].startswith("Независимо проверьте замороженный коммит")
                   for row in rows):
                yield directory, rows

    report = cwd / "report.txt"
    report.write_text("before fixture review-resume\n")
    check_marker = root / "check-ran"
    check = cwd / "check.sh"
    check.write_text('#!/bin/sh\nset -eu\ngrep -qx "after fixture review-resume" report.txt\n'
                     f'printf x >> "{check_marker}"\n')
    check.chmod(0o700)
    git("init", "-q")
    git("add", "report.txt", "check.sh")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@localhost", "commit", "-qm", "fixture")
    original = git("rev-parse", "HEAD")
    previous_status = git("status", "--short")
    screen.send(b"\t\t")
    until(screen, lambda _: "Orchestrate" in screen.vt.line(-2), "ordinary orchestration mode")
    local(screen, "/propose ORCHESTRATION_REVIEW_RESUME_FIXTURE")
    until(screen, lambda frame: "./check.sh" in frame and "Verify review-resume fixture" in frame,
          "review and command require approval")
    assert not check_marker.exists()
    screen.send(b"\r")
    store = root / "home/.ansa/orchestration"
    pause = "Orchestration paused · Tool budget reached (tool_round_limit) · /sessions for options"
    until(screen, lambda _: pause in body(screen)
          and "Ctrl+C stop" not in screen.vt.line(-2)
          and any(row["kind"] == "pause" and row.get("diagnostic") == "tool_round_limit"
                  for _, rows in reviewer_records() for row in rows),
          "chat shows why the read-only reviewer stopped and how to resume", timeout=15)
    open_activity(screen)
    until(screen, lambda _: pause in " ".join(activity_body(screen).split()), "Activity also shows the paused run")
    close_activity(screen)
    checkout, = store.glob("*/*/checkout")
    run = checkout.parent
    frozen = (run / "candidate-0").read_text()
    assert git("show", f"{frozen}:report.txt", path=checkout) == "after fixture review-resume"
    assert check_marker.read_text() == "x"
    (reviewer, paused), = reviewer_records()
    reads = ["ansa-candidate.diff", "approved-plan.json", "checkout/report.txt"]
    rounds = 1 if more_segments else 2
    assert [row["invocation"]["arguments"]["path"] for row in paused
            if row["kind"] == "intent"] == reads[:rounds]
    assert sum(row["kind"] == "outcome" for row in paused) == rounds
    assert not any(row["kind"] in ("cancel", "done") for row in paused)
    local(screen, "/exit")
    assert screen.finish()["exit"] == 0

    restarted = start(screen.child.args[0], root, root / "home", cwd,
                      argv_extra=["--session", run.parent.name])
    screen.additional_screens = [("restart", restarted)]
    open_activity(restarted)
    until(restarted, lambda _: "Paused · Tool budget reached" in activity_body(restarted),
          "archived agent card shows the original cause after restart")
    close_activity(restarted)
    local(restarted, "/sessions")
    until(restarted, lambda frame: "Resume orchestration" in frame, "saved run can resume")
    restarted.send(b"\r")
    if more_segments:
        until(restarted, lambda _: pause in body(restarted)
              and "Ctrl+C stop" not in restarted.vt.line(-2)
              and any(sum(row["kind"] == "pause" for row in rows) == 2
                      for _, rows in reviewer_records()),
              "review reaches a second resumable segment", timeout=15)
        assert not (run / "release.json").exists()
        local(restarted, "/sessions")
        until(restarted, lambda frame: "Resume orchestration" in frame, "resume the same reviewer again")
        restarted.send(b"\r")
    until(restarted, lambda _: (run / "summary-admitted").is_file(), "durable candidate acceptance", timeout=15)
    assert "Verified changes" not in body(restarted)
    open_activity(restarted)
    until(restarted, lambda frame: "Independent review · passed" in frame, "resumed verification in Activity")
    select_result(restarted, "report.txt · +1 −1")
    restarted.send(b"\r")
    until(restarted, lambda frame: "Verified changes" in frame and "after fixture review-resume" in frame, "resumed candidate diff")
    assert git("rev-parse", "ansa-result", path=checkout) == frozen
    assert json.loads((run / "release.json").read_text())["candidate"] == frozen
    assert git("rev-parse", "HEAD") == original and git("status", "--short") == previous_status
    assert report.read_text() == "before fixture review-resume\n"
    assert check_marker.read_text() == "x", "Resume repeated the required command"
    (resumed_reviewer, resumed), = reviewer_records()
    assert resumed_reviewer == reviewer and resumed[:len(paused)] == paused
    assert [row["kind"] for row in resumed[len(paused):] if row["kind"] in
            ("accepted", "resume", "cancel", "pause", "done")] == [
        *(["resume", "pause"] if more_segments else []), "resume", "done",
    ]
    assert [row["invocation"]["arguments"]["path"] for row in resumed[len(paused):]
            if row["kind"] == "intent"] == reads[rounds:]
    edit_intents = [row for row in records(root)
                    if row["kind"] == "intent" and row["invocation"]["name"] == "edit_file"]
    assert len(edit_intents) == 1, "Resume dispatched another edit"
    edit_operation = edit_intents[0]["invocation"]["operation"]
    edit_outcome, = [row["result"] for row in records(root)
                     if row["kind"] == "outcome" and row["result"]["operation"] == edit_operation]
    assert json.loads(edit_outcome["output"])["applied"]
    restarted.result = restarted.finish(signal.SIGTERM)
    assert restarted.result["exit"] == 143 and restarted.result["termios_restored"]
    return "normal"


def openrouter_orchestration(screen, root, cwd):
    until(screen, lambda frame: "deepseek/deepseek-v4.1-flash-1017" in frame
          and screen.vt.line(-4).startswith("  ›"), "pinned OpenRouter model")
    screen.send(b"\t\t")
    until(screen, lambda frame: "Orchestrate" in screen.vt.line(-2), "OpenRouter plan mode")
    held_child = root / "hold-orchestration-child"
    held_summary = root / "hold-orchestration-summary"
    held_child.touch()
    held_summary.touch()
    prompt = "summarize fixture " + ("details " * 70) + "END_OF_USER_REQUEST"
    local(screen, "/propose " + prompt)
    until(screen, lambda frame: "OPENROUTER_CARBON_PLAN" in frame and "Start" in frame, "validated strict plan")
    assert not (root / "home/.ansa/orchestration").exists()
    assert "Follow-up recommendation" in visible(screen)
    screen.send(b"\r")
    open_activity(screen)
    until(screen, lambda frame: "0/1 steps done" in frame, "read-only plan starts despite a post-report recommendation")
    close_activity(screen)
    until(screen, lambda _: "Agents · 0/1 steps done · Ctrl+T Agents" in body(screen),
          "chat shows compact progress")
    assert "OPENROUTER_CARBON_PLAN" not in body(screen)
    local(screen, "/effort low")
    until(screen, lambda frame: "Wait for orchestration to finish before switching models" in frame,
          "the orchestration generation remains fixed while a helper runs")
    screen.send(b"\x7f" * len("/effort low"))
    screen.send("keep draft")
    until(screen, lambda frame: "keep draft" in screen.vt.line(-4), "draft retained while helper runs")
    assert "Draft · send after the task finishes" not in visible(screen)
    open_activity(screen)
    held_child.unlink()
    until(screen, lambda frame: "Writing the summary" in frame
          and "Draft · send after the task finishes" in frame, "summary phase comes from coordinator state")
    close_activity(screen)
    until(screen, lambda _: "Writing the summary · Ctrl+T Agents" in body(screen),
          "chat shows the main agent's summary phase")
    held_summary.unlink()
    until(screen, lambda frame: "OPENROUTER_CARBON_DONE" in frame
          and "Ctrl+T Agents" not in body(screen) and "(response preview)" not in frame,
          "main agent's committed summary", timeout=15)
    assert "Approved plan" not in body(screen)
    assert "summarize fixture" in visible(screen) and "END_OF_USER_REQUEST" in visible(screen) and "keep draft" in screen.vt.line(-4)
    assert not any(row.get("text") == "keep draft" for row in records(root))
    open_activity(screen)
    until(screen, lambda frame: "Approved plan" in frame, "approved plan in Activity after completion")
    select_result(screen, "Approved plan")
    screen.send(b"\r")
    until(screen, lambda frame: "OPENROUTER_CARBON_PLAN" in frame, "read approved plan from its journal")
    escape(screen)
    until(screen, lambda _: activity_open(screen), "approved plan returns to Activity")
    close_activity(screen)
    screen.send(b"\x03")
    until(screen, lambda _: "keep draft" not in screen.vt.line(-4), "draft cleared")
    local(screen, "/exit")
    return "normal"


def configure_plus_roles(screen, pending=False):
    if not pending:
        until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "SIWC adapter starts Carbon")
        local(screen, "/orchestrate+")
    until(screen, lambda frame: "Save role models" in frame, "all three role selectors")
    for role, model, model_offset, effort in [
        ("Strong", "gpt-6.2-sol", 0, "high"),
        ("Medium", "gpt-6.1-sol", 1, "medium"),
        ("Weak", "gpt-6.1-luna", 2, "low"),
    ]:
        screen.send(b"\r")
        until(screen, lambda frame: f"{role} · model" in frame, f"{role} model chooser")
        screen.send(b"\x1b[B" * model_offset + b"\r")
        until(screen, lambda frame: f"{role} · {model}" in frame and effort in frame,
              f"{role} model's supported effort")
        screen.send(b"\x1b[B\r")
        until(screen, lambda frame: "Save role models" in frame and f"{model} · {effort}" in frame,
              f"{role} selection")
    screen.send(b"\r")
    if not pending:
        until(screen, lambda frame: "Orchestrate+ role models saved" in frame, "durable role profile")


def siwc_orchestrate_plus(screen, root, cwd):
    implementation_label = "</>  Implementation   gpt-6.1-luna"
    review_label = "±   Review           gpt-6.2-sol"
    def git(*args, path=cwd):
        return subprocess.check_output(["git", *args], cwd=path, text=True)

    report = cwd / "report.txt"
    report.write_text("before fixture\n")
    check = cwd / "check.sh"
    marker = root / "check-ran"
    check.write_text(f'#!/bin/sh\nset -eu\ngrep -q "^after fixture" report.txt\ncat report.txt >> "{marker}"\nprintf "fixture-check-output\\n"\n')
    check.chmod(0o700)
    git("init", "-q")
    git("add", "report.txt", "check.sh")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@localhost", "commit", "-qm", "fixture")
    original = git("rev-parse", "HEAD")
    configure_plus_roles(screen)
    local(screen, "/model gpt-6.1-sol")
    until(screen, lambda frame: "Default" in frame and "Enter apply" in frame, "default conversation effort")
    screen.send(b"\r")
    until(screen, lambda _: ready(screen, "gpt-6.1-sol"), "different conversation model active")
    prior = "PLUS_BASE_CONTEXT"
    screen.send(prior + "\r")
    until(screen, lambda frame: completed(root, prior) and "PLUS_CONTEXT_READY" in frame
          and "Ctrl+C stop" not in screen.vt.line(-2),
          "previous Work turn from a different model settled")
    prompt = "Exercise quick, fresh, and final review decisions"
    screen.send("/propose+ " + prompt + "\r")
    until(screen, lambda frame: all(label in frame for label in ("PLUS_CARBON_PLAN", "Start", "Refine", "Cancel")),
          "approval shows plan and role models")
    frame = visible(screen)
    assert all(f"{model} · {effort}" in frame for model, effort in [
        ("gpt-6.2-sol", "high"), ("gpt-6.1-sol", "medium"), ("gpt-6.1-luna", "low")])
    assert "./check.sh" in frame and not marker.exists()
    ledgers = root / "home/.ansa/orchestration"
    assert not ledgers.exists()
    assert report.read_text() == "before fixture\n" and not marker.exists()
    assert len(journals(root)) == 1, "survey repair launched child sessions before approval"
    before_approval = [json.loads(line)["stage"] for line in (root / "plus-requests.jsonl").read_text().splitlines()]
    assert before_approval == ["prior-work", "survey-for-implementation", "strong-plan"], before_approval
    holds = {stage: root / f"hold-plus-{stage}"
             for stage in ("worker-rejected", "cancel-chat", "whole-review")}
    for hold in holds.values():
        hold.touch()

    def held(stage):
        trace = root / "plus-requests.jsonl"
        return f'"stage":"{stage}"' in trace.read_text() if trace.is_file() else False

    def running_card(detail, title):
        rows = visible(screen).splitlines()
        return any(detail in row and title in rows[index - 1] and "Running" in rows[index + 1]
                   for index, row in enumerate(rows[1:-1], start=1))

    screen.send(b"\r")
    until(screen, lambda _: held("worker-rejected") and body(screen).count(prompt) == 1
          and "Agents · 0/2 steps done · Ctrl+T Agents" in body(screen),
          "the main conversation shows one request and compact progress")
    def active_question(text):
        return next((row for row in records(root)
                     if row["kind"] == "accepted" and row["text"] == text), None)

    cancelled_chat = "PLUS_CANCEL_CHAT"
    screen.send(cancelled_chat + "\r")
    until(screen, lambda frame: active_question(cancelled_chat) and held("cancel-chat") and cancelled_chat in frame,
          "the main chat starts its own stream while the worker is held")
    screen.send(b"\x03")
    until(screen, lambda _: any(row["kind"] == "cancel" and
          row["turn"] == active_question(cancelled_chat)["turn"] for row in records(root)),
          "Ctrl+C cancels the foreground stream without stopping the worker")
    assert all(label not in body(screen) for label in (
        "PLUS_CARBON_PLAN", implementation_label, "Conversation agents",
    ))
    open_activity(screen)
    until(screen, lambda frame: all(label in frame for label in (
        "Proposed plan", "Approved plan", "0/2 steps done",
        implementation_label, "Running",
    )),
          "worker active and historical plan links loaded before the first step")
    assert activity_body(screen).count("Proposed plan") == 1 and prompt not in activity_body(screen)
    assert prompt in body(screen) and "PLUS_CARBON_PLAN" not in body(screen)
    paint_quiet(screen)
    row = next(index for index, line in enumerate(visible(screen).splitlines())
               if implementation_label in line)
    click(screen, screen.vt.line(row).index(implementation_label), row)
    until(screen, lambda frame: "Agent transcript" in frame and "Assignment" in frame,
          "clicking the model row in Activity opens the worker's transcript")
    escape(screen)
    until(screen, lambda frame: activity_open(screen) and "0/2 steps done" in frame,
          "Escape restores live Activity")
    select_result(screen, "Set report to after fixture")
    screen.send(b"\r")
    until(screen, lambda frame: "Agent transcript" in frame and "Assignment" in frame,
          "Enter opens the selected card in Activity")
    escape(screen)
    until(screen, lambda frame: activity_open(screen) and "0/2 steps done" in frame,
          "Escape restores the worker's live activity")
    select_result(screen, "Approved plan")
    screen.send(b"\r")
    until(screen, lambda frame: "PLUS_CARBON_PLAN" in frame, "approved plan opens on demand")
    escape(screen)
    until(screen, lambda _: activity_open(screen), "Escape returns from the plan to Activity")
    close_activity(screen)
    at = len(screen.raw)
    screen.resize(140, 38)
    screen.vt = Terminal(140, 38)
    screen.wait(b"\x1b[H\x1b[2J", since=at)
    local(screen, "/agents")
    until(screen, lambda frame: agents_open(screen) and prompt in frame
          and running_card(implementation_label, "Set report to after fixture"),
          "/agents shows running worker beside the main conversation")
    stages = [json.loads(line)["stage"] for line in (root / "plus-requests.jsonl").read_text().splitlines()]
    assert stages == [*before_approval, "worker-rejected", "cancel-chat"], stages
    paint_quiet(screen)
    row = next(i for i in range(screen.vt.rows) if implementation_label in screen.vt.line(i))
    click(screen, screen.vt.line(row).index("Implementation"), row)
    until(screen, lambda frame: "Agent transcript" in frame and "Assignment" in frame
          and "Verified dependencies" not in frame, "worker chat opens in the right panel")
    click(screen, 4, screen.vt.rows - 4)
    question = "PLUS_CHAT_QUESTION"
    screen.send(question + "\r")
    until(screen, lambda frame: active_question(question) and question in frame
          and "Agent transcript" in frame, "the left chat accepts a question with the transcript open")
    until(screen, lambda frame: completed(root, question) and "PLUS_CHAT_ANSWER" in frame,
          "the main agent answers while the worker stream is still held")
    assert holds["worker-rejected"].exists() and not held("reject")
    holds["worker-rejected"].unlink()
    until(screen, lambda frame: "WORKER_WITHOUT_EVIDENCE" in frame,
          "open transcript receives the completed report without refresh", timeout=15)
    assert '"findings":' not in visible(screen)
    escape(screen)
    until(screen, lambda _: held("whole-review") and agents_open(screen)
          and running_card(review_label, "PLUS_CARBON_PLAN"),
          "already-open Activity receives the running strong reviewer", timeout=35)
    escape(screen)
    if reading(screen):
        escape(screen)
    holds["whole-review"].unlink()
    def completed_plus_synthesis(frame):
        rows = records(root)
        turns = {event["turn"] for event in rows if event.get("handoff") is True}
        return ("PLUS_CARBON_DONE" in frame and "(response preview)" not in frame
                and "Ctrl+C stop" not in screen.vt.line(-2)
                and any(event["kind"] == "done" and event["turn"] in turns for event in rows))

    until(screen, completed_plus_synthesis, "durable Plus synthesis and idle composer", timeout=45)
    assert all(label not in body(screen) for label in (
        "Ctrl+T Agents", "Conversation agents", "┬   Coordinator      gpt-6.1-sol",
    ))

    checkout, = ledgers.glob("*/*/checkout")
    assert git("show", "ansa-result:report.txt", path=checkout) == "after fixture reviewed\n"
    assert git("rev-parse", "HEAD") == original and report.read_text() == "before fixture\n"
    assert not git("status", "--short", "--untracked-files=no")
    assert marker.read_text() == "after fixture\nafter fixture reviewed\n"
    release = json.loads((checkout.parent / "release.json").read_text())
    assert release["candidate"] == git("rev-parse", "ansa-result", path=checkout).strip()
    assert git("diff", "--name-only", release["baseline"], release["candidate"], path=checkout) == "report.txt\n"
    local(screen, "/basic")
    until(screen, lambda _: ready(screen, "gpt-6.2-sol")
          and all("Orchestrate+" not in screen.vt.line(row) for row in (0, -2)),
          "return to Work in the same conversation")
    local(screen, "/agents")
    until(screen, lambda frame: agents_open(screen) and review_label in frame,
          "Work opens the same completed agent cards")
    screen.send(b"\tg")
    until(screen, lambda _: "quick / Set report to after fixture" in activity_body(screen)
          and "├─ 01" in activity_body(screen) and "0 calls" in activity_body(screen),
          "worker attempts appear under one approved step")
    assert activity_body(screen).count("Set report to after fixture") == 1
    for _ in range(12):
        screen.send(b"\x1b[B")
        paint_quiet(screen)
        if "Attempt 01" in visible(screen):
            break
    else:
        raise AssertionError(("attempt preview", visible(screen)))
    screen.send(b"\r")
    until(screen, lambda frame: "Agent transcript" in frame and "Assignment" in frame,
          "the selected attempt opens its own transcript")
    escape(screen)
    until(screen, lambda _: agents_open(screen), "Esc returns to the grouped agents")
    escape(screen)
    until(screen, lambda _: not agents_open(screen), "close the agent list")
    followup = "PLUS_WORK_FOLLOWUP"
    screen.send(followup + "\r")
    until(screen, lambda frame: completed(root, followup) and "PLUS_CONTINUITY_OK" in frame,
          "the strong model continues the original conversation")
    accepted = [row for row in records(root) if row["kind"] == "accepted"]
    first_draft, repair_draft = [row for row in accepted if row.get("draft")]
    assert first_draft["text"] == prompt
    summary_turn, = [row for row in accepted if row.get("handoff")]
    continued, = [row for row in accepted if row["text"] == followup]
    chat_turn = active_question(question)
    assert chat_turn["mode"] == "plan" and chat_turn["orchestration_chat"] is True
    assert not chat_turn.get("handoff")
    assert any(item.get("content") == question for item in chat_turn["next"]["input"])
    assert any("PLUS_CHAT_ANSWER" in str(item.get("content")) for item in continued["next"]["input"]
               if item.get("role") == "assistant")
    for row in (first_draft, repair_draft, chat_turn, summary_turn, continued):
        request = row["next"]
        assert request["binding"]["requested_model"] == "gpt-6.2-sol"
        assert request["effort"] == "high"
        assert any(item.get("content") == prior for item in request["input"])
    assert any("PLUS_CARBON_PLAN" in str(item.get("content")) for item in continued["next"]["input"]
               if item.get("role") == "assistant")
    trace = [json.loads(line)["stage"] for line in (root / "plus-requests.jsonl").read_text().splitlines()]
    assert trace == [
        "prior-work", "survey-for-implementation", "strong-plan", "worker-rejected", "cancel-chat", "active-chat",
        "reject", *["worker-rejected", "reject"] * 2,
        "escalate-quick", "quick-fix", "quick-verify",
        *["worker-rejected", "reject"] * 3, "escalate-fresh", "fresh-coordinate",
        "fresh-worker", "fresh-verify", "whole-review", "review-coordinate",
        "review-fix", "targeted-review", "summary", "later-work",
    ], trace
    reviewers = []
    for directory in (root / "home/.ansa/sessions").iterdir():
        if directory.is_dir() and not directory.is_symlink():
            rows = session_cases.decode({path.name: path.read_bytes() for path in directory.glob("part-*.log")})
            turns = [row["turn"] for row in rows if row["kind"] == "accepted" and
                     row["text"].startswith(("Perform the whole candidate's", "Recheck the preceding findings"))]
            if turns:
                reviewers.append(turns)
    assert reviewers == [["plus-review-0", "plus-review-1"]], reviewers
    before = journals(root)
    archive = reopen_agents(screen, root, cwd, checkout.parent.parent.name)
    paint_quiet(archive)
    archive.send(b"\t")
    until(archive, lambda _: "Tab → chat" in archive.vt.line(-2),
          "keyboard focus moved to the archived Agents pane")
    archive.send(b"g")
    until(archive, lambda _: "quick / Set report to after fixture" in activity_body(archive)
          and "3 attempts" in activity_body(archive)
          and "└─ 03" in activity_body(archive) and "0 calls" in activity_body(archive),
          "archive restores original step and numbered attempts")
    assert activity_body(archive).count("Set report to after fixture") == 1
    for _ in range(12):
        archive.send(b"\x1b[B")
        paint_quiet(archive)
        if "Attempt 01" in visible(archive):
            break
    else:
        raise AssertionError(("archived attempt preview", visible(archive)))
    archive.send(b"\r")
    until(archive, lambda frame: "Agent transcript" in frame and "Assignment" in frame,
          "selected archived attempt opens its original journal")
    assert journals(root) == before
    archive.send(b"\t")
    local(archive, "/exit")
    archive.result = archive.finish()
    assert archive.result["exit"] == 0
    return "normal"


def siwc_orchestrate_plus_budget(screen, root, cwd, *, capped=False):
    (root / "orchestration-plus-budget").touch()
    report = cwd / "report.txt"
    original = "ORIGINAL\n" + "abcdefghijklmnopqrstuvwxyz" * 3 + "\n"
    report.write_text(original)
    subprocess.run(["git", "init", "-q"], cwd=cwd, check=True)
    subprocess.run(["git", "add", "report.txt"], cwd=cwd, check=True)
    subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@localhost",
                    "commit", "-qm", "fixture"], cwd=cwd, check=True)
    configure_plus_roles(screen)
    local(screen, "/propose+ Read and update report.txt")
    until(screen, lambda frame: "Budget regression" in frame and "Start" in frame, "approved budget test plan")
    screen.send(b"\r")
    if capped:
        until(screen, lambda frame: "Orchestration paused" in frame and "tool_round_limit" in frame,
              "worker honours the configured budget", timeout=35)
        rows = records(root)
        intents = [row["invocation"]["name"] for row in rows if row["kind"] == "intent"]
        assert intents == ["read_file"] * 32
        assert not any(row["kind"] == "resume" for row in rows)
        assert report.read_text() == original
        local(screen, "/exit")
        return "normal"
    until(screen, lambda frame: "BUDGET_WORK_COMPLETE" in frame, "worker completed 66 calls without a budget pause", timeout=35)
    rows = records(root)
    intents = [row["invocation"] for row in rows if row["kind"] == "intent"]
    assert [v["name"] for v in intents] == ["read_file"] * 65 + ["edit_file"]
    assert [int(v["arguments"]["offset"].lexeme) for v in intents[:-1]] == list(range(65))
    contents = [json.loads(row["result"]["output"]) for row in rows if row["kind"] == "outcome"]
    assert [v["content"] for v in contents[:-1]] == list(original[:65]) and contents[-1]["applied"]
    assert not any(row["kind"] in ("pause", "resume") for row in rows)
    checkout, = (root / "home/.ansa/orchestration").glob("*/*/checkout")
    actual = subprocess.check_output(["git", "show", "ansa-result:report.txt"], cwd=checkout, text=True)
    assert actual == original.replace("ORIGINAL", "UPDATED") and report.read_text() == original
    local(screen, "/exit")
    return "normal"


def siwc_orchestrate_plus_plan_only(screen, root, cwd):
    configure_plus_roles(screen)
    screen.send(b"\t" * 4)
    until(screen, lambda _: "Review plan" in screen.vt.line(-2), "Tab selects review with role models")
    screen.send("PLUS_PLAN_ONLY\r")
    until(screen, lambda frame: "Put a sock on the table" in body(screen)
          and "Ctrl+C stop" not in screen.vt.line(-2), "plan-only goes straight to the conversation")
    assert "[Start]" not in visible(screen) and "Refine" not in visible(screen)
    assert not (root / "home/.ansa/orchestration").exists()
    stages = [json.loads(line)["stage"] for line in (root / "plus-requests.jsonl").read_text().splitlines()]
    assert stages == ["plan-only"], stages
    screen.send(b"\x14")
    until(screen, lambda frame: agents_open(screen) and "Agents  Activity  Shell" in frame
          and "A tiny museum" in frame, "Ctrl+T opens Agents beside the plan")
    paint_quiet(screen)
    row = next(row for row in range(screen.vt.rows) if "Agents  Activity  Shell" in screen.vt.line(row))
    click(screen, screen.vt.line(row).index("Shell"), row)
    until(screen, lambda frame: "Agent terminal" in frame and "A tiny museum" in frame,
          "Shell opens in the same right panel")
    escape(screen)
    until(screen, lambda _: agents_open(screen), "Esc returns to Agents")
    local(screen, "/exit")
    return "normal"


def siwc_orchestrate_plus_blocked(screen, root, cwd, reject=False, clarify=False):
    hold = root / "hold-plus-worker-blocked"
    if clarify:
        hold.touch()
    (root / "orchestration-plus-blocked").touch()
    if reject:
        (root / "orchestration-plus-reject-summary").touch()
    configure_plus_roles(screen)
    screen.send(b"\t\t\t")
    until(screen, lambda _: "Orchestrate+" in screen.vt.line(-2), "orchestration mode")
    local(screen, "/propose+ Inspect Git status with the approved read scope")
    until(screen, lambda frame: "PLUS_BLOCKED_PLAN" in frame and "Start" in frame,
          "read-only plan approval")
    screen.send(b"\r")
    if clarify:
        trace = root / "plus-requests.jsonl"
        until(screen, lambda _: trace.is_file() and '"stage":"worker-blocked"' in trace.read_text(),
              "Plus worker holds the first response")
        local(screen, "/clarify Focus verification on staged files")
        ledgers = root / "home/.ansa/orchestration"
        def events():
            return [json.loads(path.read_text())["body"]["event"]
                    for path in sorted(ledgers.glob("*/*/ledger/event-*.json"))]
        until(screen, lambda _: any(event.get("event") == "clarification" for event in events()),
              "active Plus step persists its incoming clarification")
        hold.unlink()

    def handoff_event(kind):
        rows = records(root)
        turn = next((row["turn"] for row in rows if row.get("handoff") is True), None)
        return turn is not None and any(row["kind"] == kind and row.get("turn") == turn for row in rows)

    if reject:
        until(screen, lambda _: handoff_event("pause"), "failed synthesis pauses durably")
        screen.send(b"\x03")
        until(screen, lambda _: handoff_event("cancel"), "explicit cancel after synthesis failure")
    else:
        until(screen, lambda frame: handoff_event("done") and "PLUS_STOPPED" in frame,
              "parent answers why the approved run stopped")
    if clarify:
        stages = [json.loads(line)["stage"] for line in trace.read_text().splitlines()]
        assert stages.index("clarify-step") < stages.index("verify-blocked"), stages
        ledger = events()
        decided, = [i for i, row in enumerate(ledger) if row.get("event") == "coordinator_decision"]
        stopped, = [i for i, row in enumerate(ledger) if row.get("event") == "plus_stopped"]
        assert decided < stopped
    until(screen, lambda _: "Tab mode" in screen.vt.line(-2), "parent idle after stopped handoff")
    local(screen, "/basic")
    until(screen, lambda _: ready(screen, "gpt-6.2-sol")
          and "Orchestrate+" not in screen.vt.line(-2), "return to Work")
    followup = "PLUS_BLOCKED_FOLLOWUP"
    screen.send(followup)
    until(screen, lambda _: screen.vt.line(-4) == "  › " + followup
          and "Ctrl+F Files" in screen.vt.line(-1), "the follow-up can be submitted after the summary")
    screen.send(b"\r")
    until(screen, lambda frame: completed(root, followup) and "PLUS_BLOCKED_CONTEXT_RETAINED" in frame,
          "normal Work turn receives the authoritative stop evidence")
    rows = records(root)
    handoff, = [row for row in rows if row.get("handoff") is True]
    evidence = json.loads(handoff["text"])
    assert evidence["orchestration_outcome"] == "stopped" and evidence["reported_status"] == "blocked"
    assert evidence["reason"] == "Git state could not be independently verified"
    assert handoff["next"]["binding"]["requested_model"] == "gpt-6.2-sol"
    assert not any(row["kind"] == "outcome" for row in rows)
    run, = (root / "home/.ansa/orchestration").glob("*/*")
    assert not (run / "checkout").exists() and not (run / "release.json").exists()
    events = [json.loads(path.read_text())["body"]["event"] for path in sorted((run / "ledger").glob("event-*.json"))]
    stopped, = [event for event in events if event["event"] == "plus_stopped"]
    assert stopped["step"] == evidence["task_id"] == "status"
    assert stopped["phase"] == evidence["phase"] == "coordinator verification"
    assert stopped["report"]["status"] == evidence["reported_status"]
    assert stopped["report"]["summary"] == evidence["reason"]
    receipt = run / "summary-admitted"
    assert receipt.read_text() == run.name
    if reject:
        # Simulate a lost delivery receipt. Resuming a stopped ledger must only
        # reconcile the original handoff, even after the user cancelled synthesis.
        before_journals = journals(root)
        receipt.unlink()
        local(screen, "/sessions")
        until(screen, lambda frame: "Resume orchestration" in frame and "Stopped at status" in frame,
              "stopped run is discoverable from its persisted ledger")
        screen.send(b"\r")
        until(screen, lambda _: receipt.exists(), "recover stopped handoff without restarting workers")
        assert receipt.read_text() == run.name and journals(root) == before_journals
    stages = [json.loads(line)["stage"] for line in (root / "plus-requests.jsonl").read_text().splitlines()]
    expected = ["strong-plan", "worker-blocked"]
    if clarify:
        expected.append("clarify-step")
        if "worker-clarified" in stages:
            expected.append("worker-clarified")
    assert stages == expected + ["verify-blocked", "stopped-summary", "later-work"], stages
    if reject:
        local(screen, "/exit")
    else:
        before = journals(root)
        archive = reopen_agents(screen, root, cwd, run.parent.name)
        until(archive, lambda _: "status /" in activity_body(archive)
              and "┬   Coordinator      gpt-6.1-sol" in activity_body(archive)
              and activity_body(archive).count("× Blocked") == 2,
              "archive uses actual blocked verdicts and role models")
        assert journals(root) == before
        local(archive, "/exit")
        archive.result = archive.finish()
        assert archive.result["exit"] == 0
    return "normal"


def siwc_orchestrate_plus_implement(screen, root, cwd):
    (root / "orchestration-plus-implement").touch()
    report = cwd / "report.txt"
    report.write_text("before fixture\n")
    marker = root / "implementation-check-ran"
    check = cwd / "check.sh"
    check.write_text(f'#!/bin/sh\nset -eu\ngrep -q "^after fixture" report.txt\ntouch "{marker}"\n')
    check.chmod(0o700)
    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "SIWC adapter starts in Work")
    prompt = "Change report.txt to after fixture and run the test\nInspect /files"
    screen.send("/propose+ " + prompt + "\r")
    until(screen, lambda frame: "Save role models" in frame, "first use asks for role models")
    assert not any(row["kind"] == "accepted" for row in records(root))
    screen.send(b"\r")
    until(screen, lambda frame: "Strong · model" in frame, "open the model chooser")
    escape(screen)
    until(screen, lambda frame: "Save role models" in frame, "return to roles without losing the task")
    configure_plus_roles(screen, pending=True)
    until(screen, lambda frame: all(label in frame for label in (
        "MISLABELED_INVESTIGATION", "Start read only", "Implement",
    )), "the model mislabeled the requested change as an investigation")
    assert not (root / "home/.ansa/orchestration").exists()
    screen.send(b"\x1b[B\x1b[B")
    until(screen, lambda frame: "[Implement]" in frame, "Implement is selected")
    screen.send(b"\r")
    until(screen, lambda frame: all(label in frame for label in (
        "IMPLEMENT_SCOPED_CHANGE", "Change the fixture report", "report.txt", "./check.sh", "[Start]",
    )), "a scoped implementation with executable verification requires fresh approval")
    assert not (root / "home/.ansa/orchestration").exists()
    rows = records(root)
    drafts = [row for row in rows if row["kind"] == "accepted"]
    assert len(drafts) == 2 and all(row.get("draft") for row in drafts)
    assert drafts[0]["text"] == prompt and drafts[0]["mode"] == "basic"
    assert not any(row["kind"] in ("intent", "outcome") for row in rows)
    assert report.read_text() == "before fixture\n" and not marker.exists()
    stages = [json.loads(line)["stage"] for line in (root / "plus-requests.jsonl").read_text().splitlines()]
    assert stages == ["mislabeled-investigation", "implement-proposal"], stages
    escape(screen)
    until(screen, lambda frame: "[Start]" not in frame, "unapproved implementation is dismissed")
    local(screen, "/exit")
    return "normal"


def siwc_orchestration_direct(screen, root, cwd):
    prompt = "DIRECT_SIWC_FIXTURE"
    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "synthetic SIWC conversation is ready")
    local(screen, "/orchestrate " + prompt)
    until(screen, lambda frame: completed(root, prompt) and "DIRECT_SIWC_DONE" in frame,
          "SIWC receives a tool call, a structured child outcome, and a normal lead response")
    assert "[Start]" not in visible(screen)
    rows = records(root)
    accepted, = [row for row in rows if row["kind"] == "accepted" and row["text"] == prompt]
    assert accepted["mode"] == "basic" and accepted["orchestration_lead"] and not accepted.get("draft")
    assert len(list((root / "home/.ansa/sessions").iterdir())) == 2
    assert sorted(row["invocation"]["name"] for row in rows if row["kind"] == "intent") == [
        "delegate_task", "list_directory"]
    sessions = root / "home/.ansa/sessions"
    child, = [directory for directory in sessions.iterdir()
              if json.loads((directory / "info.json").read_text()).get("kind") == "agent"]
    events = session_cases.decode({path.name: path.read_bytes() for path in child.glob("part-*.log")})
    rejected, = [row for row in events if row["kind"] == "tool_batch_rejected"]
    assert rejected["call_id"] == "fixture-rejected-directory"
    assert not any(row["kind"] == "pause" for row in events)
    intent, = [row["invocation"] for row in events if row["kind"] == "intent"]
    assert intent["name"] == "list_directory" and intent["call"] != rejected["call_id"]
    parent = json.loads((child / "info.json").read_text())["parent"]
    restored = reopen_agents(screen, root, cwd, parent)
    until(restored, lambda _: "Inspect the synthetic" in activity_body(restored)
          and "· Done" in activity_body(restored), "catalog summary shows the recovered child as completed")
    local(restored, "/exit")
    assert restored.finish()["exit"] == 0
    return "normal"


def siwc_direct_edit_check(screen, root, cwd):
    report = cwd / "report.txt"
    tail = "Unchanged fixture line.\n" * 7000
    report.write_text("before fixture\n" + tail)
    check = cwd / "check.sh"
    script = 'set -eu\ngrep -qx "after fixture" report.txt\nprintf "%s\\n" DELEGATED_EDIT_PASS\n'
    check.write_text(script)
    subprocess.run(["git", "init", "-q"], cwd=cwd, check=True)
    subprocess.run(["git", "add", "report.txt", "check.sh"], cwd=cwd, check=True)
    subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@localhost",
                    "commit", "-qm", "original"], cwd=cwd, check=True)
    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "lead ready")
    prompt = "Update the report and test the change"
    local(screen, "/orchestrate " + prompt)
    until(screen, lambda frame: "DELEGATED_EDIT_VERIFIED" in frame and completed(root, prompt),
          "lead saw the real diff and the passing check in its original shell", timeout=25)
    assert check.read_text() == script and report.read_text() == "after fixture\n" + tail
    rows = records(root)
    child, = [row["configuration"]["epoch"]["exact_state"] for row in rows
              if row["kind"] == "init" and "orchestration_parent" in row["configuration"]["epoch"]["exact_state"]]
    assert child["orchestration_writes"] == ["report.txt"]
    assert child["orchestration_reads"] == ["report.txt", "check.sh"] and "orchestration_git_snapshot" not in child
    assert not any(row["kind"] in ("pause", "resume") for row in rows)
    intents = [row["invocation"] for row in rows if row["kind"] == "intent"]
    assert [op["name"] for op in intents].count("terminal_create") == 1
    assert [op["name"] for op in intents].count("delegate_task") == 1
    edits = [op["operation"] for op in intents if op["name"] == "edit_file"]
    refused, applied = [json.loads(row["result"]["output"]) for row in rows
                        if row["kind"] == "outcome" and row["result"]["operation"] in edits]
    assert refused["error"] == "file_preimage_missing" and refused["applied"] is False
    assert applied["applied"] and applied["change"]["after"] == "after fixture"
    local(screen, "/exit")
    return "normal"


def siwc_shell_colors(screen, root, cwd):
    from carbon_visual_pty import StyledTerminal

    screen.vt = StyledTerminal(100, 32)
    (cwd / "src").mkdir()
    (cwd / "src/sample").write_text('строка $ git status\n')
    subprocess.run(["git", "init", "-q"], cwd=cwd, check=True)
    for prompt in ("TEST_EXEC_COLOR_GIT", "TEST_EXEC_COLOR_PIPE", "TEST_EXEC_HISTORY"):
        until(screen, lambda _: ready(screen, "gpt-6.2-sol")
              and "Ctrl+C stop" not in screen.vt.line(-2), "ready for " + prompt)
        screen.send(prompt + "\r")
        until(screen, lambda _: completed(root, prompt), "ran " + prompt)

    open_activity(screen)
    screen.send("s")
    until(screen, lambda frame: "SHELL_HISTORY_60" in frame, "live shell output")
    at = len(screen.raw)
    screen.resize(24, 42)
    screen.vt = StyledTerminal(24, 42)
    screen.wait(b"\x1b[H\x1b[2J", since=at)
    until(screen, lambda frame: "SHELL_HISTORY_60" in frame and "Shell" in frame,
          "shell resized to a narrow viewport")
    screen.send(b"\x1b[5~" * 10)

    def glyphs():
        vt = screen.vt
        return [(ch, vt.attrs[row][col], row) for row in range(3, vt.rows - 5)
                for col, ch in enumerate(vt.cells[row]) if ch.strip()]

    def compact():
        return "".join(ch for ch, _, _ in glyphs())

    # Ignore cell wrapping when locating tokens. Read their actual colors and
    # rows from the VT; the terminal prompt itself can have different widths.
    pipe = 'rg-n"строка"src|head'
    until(screen, lambda _: pipe in compact() and compact().count("$gitstatus") >= 2,
          "old commands and prompt-like output visible in narrow shell history")
    letters = glyphs()
    text = compact()
    git_start = text.index("$gitstatus")
    git = letters[git_start + 1][1]
    argument = letters[git_start + 4][1]
    start = text.index(pipe)
    flag = letters[start + 2][1]
    assert letters[start][1] == git and git[2]
    assert letters[start + 5][1] == argument
    operator = letters[start + pipe.index('|')][1]
    assert len({git[0], argument[0], flag[0], operator[0]}) == 4
    head = letters[start + pipe.index('head'):start + len(pipe)]
    assert all(style == git for _, style, _ in head)
    assert head[-1][2] > letters[start][2], "the pipeline should wrap"
    # Real output contains exactly the same prompt-looking text as the echo.
    fake = letters[text.rindex("$gitstatus") + 1]
    assert fake[2] > letters[start][2] and fake[1][0] != git[0] and not fake[1][2]

    screen.send(b"\x1b[6~" * 10)
    until(screen, lambda frame: "SHELL_HISTORY_60" in frame, "return to live output")
    screen.resize(100, 32)
    screen.vt = StyledTerminal(100, 32)
    until(screen, lambda frame: "SHELL_HISTORY_60" in frame, "regular width restored")
    screen.send("a")
    until(screen, lambda _: activity_open(screen), "return to Activity")
    close_activity(screen)
    local(screen, "/exit")
    return "normal"


def siwc_public_progress(screen, root, cwd, build=True):
    fixture = root / "public-progress"
    source = Path(__file__).parent / "fixtures/reasoning-text.sse"
    events = [json.loads(line.removeprefix("data: ")) for line in source.read_text().splitlines() if line]
    model = "gpt-6.2-sol"
    events[0]["response"]["model"] = model
    events[-1]["response"]["model"] = model
    message = "Starting the fixture build."
    if build:
        for event in (events[11], events[12]):
            event["item"]["phase"] = "commentary"
        events[12]["item"]["content"][0]["text"] = message
        call = {"type": "function_call", "id": "item-run", "call_id": "run-build", "namespace": "omh",
                "name": "terminal_exec", "arguments": json.dumps({"command": "sh build.sh"}), "status": "completed"}
        terminal = events.pop()
        terminal["response"]["output"] = [events[10]["item"], events[12]["item"], call]
        events.extend([{"type": "response.output_item.added", "output_index": 2,
                        "item": {**call, "arguments": "", "status": "in_progress"}},
                       {"type": "response.output_item.done", "output_index": 2, "item": call}, terminal])

    def wire(rows):
        return [f"data: {json.dumps({**row, 'sequence_number': i})}\n\n" for i, row in enumerate(rows)]

    first = fixture / "0"
    first.mkdir(parents=True)
    fragments = wire(events)
    for stage, frames in [("start", fragments[:5]), ("summary", fragments[5:6]), ("end", fragments[6:])]:
        (first / stage).write_text("".join(frames))
    for stage in ["start", "summary"]:
        (first / f"hold-{stage}").touch()

    second = fixture / "1"
    second.mkdir()
    answer = "Fixture build passed." if build else "Review complete."
    plain = source.with_name("round2.sse").read_text().replace("gpt-6.1-sol", model)
    plain = plain.replace("OMH_TOOL_OK:OMH_FIXED_VALUE_42", answer)
    created, rest = plain.split("\n\n", 1)
    (second / "start").write_text(created + "\n\n")
    (second / "summary").touch()
    (second / "end").write_text(rest)
    if build:
        (cwd / "build.sh").write_text("touch started\nwhile [ ! -f finish ]; do sleep .05; done\nprintf 'OK\\n'\n")
    else:
        (second / "hold-start").touch()

    until(screen, lambda _: ready(screen, model), "progress fixture ready")
    local(screen, "/agents")
    until(screen, lambda _: agents_open(screen), "Agents remains open for this task")
    prompt = "Build the fixture." if build else "Review the fixture."
    screen.send(prompt + "\r")

    def chat():
        return " ".join(word for line in body(screen).splitlines() for word in line.partition("│")[0].split())

    until(screen, lambda _: re.search(r"waiting for model · [1-9]\d* s", chat()), "silent provider with elapsed time")
    assert "summary" not in chat().lower() and agents_open(screen)
    until(screen, lambda _: re.search(r"last event [1-9]\d* s", chat()),
          "event clock advances while the response is silent")
    (first / "hold-start").unlink()
    until(screen, lambda _: "public summary" in chat() and "last event 0 s" in chat(),
          "public delta resets the event clock before item completion")
    assert not (cwd / "started").exists() and not any(row["kind"] == "response" for row in records(root))
    (first / "hold-summary").unlink()
    if build:
        until(screen, lambda _: (cwd / "started").exists() and message in chat()
              and re.search(r"Run sh build.sh.*running", chat()), "commentary and the live build in main chat")
        assert agents_open(screen) and "public summary" in chat()
        tool_start = time.monotonic()
        (second / "hold-start").touch()
        until(screen, lambda _: re.search(r"Run sh build.sh.*running", chat())
              and time.monotonic() - tool_start >= 2, "long tool before the next request")
        (cwd / "finish").touch()
        until(screen, lambda _: "0 s this request" in chat(), "new provider request clock resets after tool")
        until(screen, lambda _: re.search(r"last event [1-9]\d* s", chat()), "silent provider event age")
        (second / "hold-start").unlink()
    final = answer if build else "Final answer"
    until(screen, lambda _: completed(root, prompt) and final in chat(), "final answer in main chat")
    assert agents_open(screen) and "public summary" in chat()
    assert b"synthetic private text" not in screen.raw and b"synthetic-opaque" not in screen.raw
    rows = records(root)
    calls = [row["invocation"]["name"] for row in rows if row["kind"] == "intent"]
    assert calls == (["terminal_exec"] if build else [])
    if build:
        (result,) = [json.loads(row["result"]["output"]) for row in rows if row["kind"] == "outcome"]
        assert result["exit_code"] == 0 and result["output"] == "OK\n"
    else:
        plain_prompt = "Check the result."
        screen.send(plain_prompt + "\r")

        def plain_chat():
            return chat().rpartition(plain_prompt)[2]

        until(screen, lambda _: re.search(r"waiting for model · [1-9]\d* s", plain_chat()), "provider with no summary")
        assert "summary" not in plain_chat().lower() and agents_open(screen)
        (second / "hold-start").unlink()
        until(screen, lambda _: completed(root, plain_prompt) and answer in plain_chat(), "plain final answer")
        assert "summary" not in plain_chat().lower() and agents_open(screen)
    local(screen, "/exit")
    return "normal"


def siwc_terminal_progress(screen, root, cwd):
    (cwd / "build-fixture.sh").write_text(
        "printf 'build started\\n'\nwhile [[ ! -f release-build ]]; do :; done\nprintf 'build finished\\n'\n")
    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "terminal fixture ready")
    local(screen, "/agents")
    screen.send("TEST_PROGRESS_BUILD\r")
    until(screen, lambda frame: "Agents" in frame and re.search(r"CPU \+[1-9]\d* ticks", frame)
          and "last output" in frame, "quiet build running with positive foreground CPU and last output", timeout=15)
    question = "Что там, ещё долго?"
    screen.send(question + "\r")
    until(screen, lambda frame: "Выполняется" in frame and "прошло" in frame
          and any(row["kind"] == "terminal_status" for row in records(root)), "answer before build is released")
    rows = records(root)
    reply, = [row for row in rows if row["kind"] == "terminal_status"]
    op = reply["observation"]["operation"]
    started, = [row for row in rows if row["kind"] == "intent"]
    assert started["invocation"]["operation"] == op and reply["status_only"] is True
    assert not any(row["kind"] in {"outcome", "steered", "done"} for row in rows)
    (cwd / "release-build").touch()
    until(screen, lambda _: completed(root, "TEST_PROGRESS_BUILD"), "original command completed")
    outcomes = [row["result"] for row in records(root) if row["kind"] == "outcome"]
    assert len(outcomes) == 1 and outcomes[0]["operation"] == op
    assert json.loads(outcomes[0]["output"])["output"] == "build started\nbuild finished\n"
    screen.send("TEST_EXEC_CANCEL\r")
    until(screen, lambda frame: "no observed CPU/I/O change" in frame and (cwd / "cancel-prefix").is_file(),
          "sleeping command with no observed changes", timeout=15)
    screen.send(b"\x03")
    until(screen, lambda frame: "Enter continue" in frame, "cancel saves outcome")
    screen.send("TEST_EXEC_CANCEL_RESUME\r")
    until(screen, lambda _: any(row["kind"] == "outcome"
          and json.loads(row["result"]["output"]).get("output") == "inspection continued\n"
          for row in records(root)), "a different command runs after cancellation", timeout=15)
    assert any(row["kind"] == "outcome" and row["result"]["effects"].lexeme == "2" for row in records(root))
    assert (cwd / "cancel-prefix").read_text() == "once\n" and not (cwd / "cancel-late").exists()
    local(screen, "/exit")
    return "normal"


def siwc_terminal_exec(screen, root, cwd):
    (cwd / "kept").mkdir()
    (cwd / "kept/check-fixture.sh").write_text(
        "printf 'checking workspace\\n'\n"
        "awk 'BEGIN { for (i=0; i<16000; i++) print \"compile progress\" }'\n"
        "printf 'error[E0061]: fixture failure\\n' >&2\nexit 7\n")
    report = cwd / "review.txt"
    report.write_text("before\n")
    subprocess.run(["git", "init", "-q"], cwd=cwd, check=True)
    subprocess.run(["git", "config", "core.pager", "cat"], cwd=cwd, check=True)
    subprocess.run(["git", "add", "review.txt"], cwd=cwd, check=True)
    report.write_text("after\n")
    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "terminal fixture ready")

    def submit(prompt, shown=None, running=False):
        until(screen, lambda _: ready(screen, "gpt-6.2-sol")
              and "Ctrl+C stop" not in screen.vt.line(-2), "idle before " + prompt)
        start = len(records(root))
        timestamp = time.monotonic()
        screen.send(prompt + "\r")
        if running:
            until(screen, lambda frame: "Run printf" in frame and "running" in frame,
                  "in-flight shell command has one short row")
        until(screen, lambda frame: completed(root, prompt) and "Fixture complete." in frame
              and "Ctrl+C stop" not in screen.vt.line(-2)
              and (shown is None or shown in frame), "completed " + prompt)
        elapsed = time.monotonic() - timestamp
        rows = records(root)[start:]
        calls = [row["invocation"]["name"] for row in rows if row["kind"] == "intent"]
        results = [json.loads(row["result"]["output"]) for row in rows if row["kind"] == "outcome"]
        rounds = sum(row["kind"] == "response" for row in rows)
        return calls, results, {"provider_rounds": rounds, "wall_seconds": elapsed}

    _, [history], _ = submit("TEST_EXEC_HISTORY")
    assert history["exit_code"] == 0 and "SHELL_HISTORY_01\n" in history["output"]
    open_activity(screen)
    screen.send("s")
    until(screen, lambda frame: "SHELL_HISTORY_60" in body(screen) and "wheel to scroll" in frame,
          "Shell follows the latest output")
    assert "SHELL_HISTORY_01" not in body(screen)
    mouse(screen, 64, 3, 10)
    until(screen, lambda frame: "3 lines back" in frame, "wheel scrolls three lines")
    screen.send(b"\x1b[5~" * 2)
    until(screen, lambda frame: re.search(r"\b[1-9]\d+ lines back\b", frame),
          "PageUp pins an older position")
    at = len(screen.raw)
    screen.resize(100, 58)
    screen.vt = Terminal(100, 58)
    screen.wait(b"\x1b[H\x1b[2J", since=at)
    until(screen, lambda frame: "lines back" in frame, "resize while reading Shell history")
    for _ in range(6):
        if "SHELL_HISTORY_01" in body(screen):
            break
        last_page = body(screen)
        screen.send(b"\x1b[5~")
        until(screen, lambda _: body(screen) != last_page, "PageUp shows older output")
    assert "SHELL_HISTORY_01" in body(screen)
    screen.send(b"\x1b[6~" * 8)
    until(screen, lambda frame: "SHELL_HISTORY_60" in body(screen) and "wheel to scroll" in frame,
          "PageDown restores the live tail")
    assert len(re.findall(r"^ *SHELL_HISTORY_\d{2}$", body(screen), re.MULTILINE)) >= 40
    screen.send("a")
    until(screen, lambda _: activity_open(screen), "Shell tabs remain accessible")
    close_activity(screen)
    screen.resize(100, 32)
    screen.vt = Terminal(100, 32)
    calls, [cold], _ = submit("TEST_EXEC_DIFF", "Run git diff --stat · exit 0")
    assert calls == ["terminal_exec"]
    calls, [diff], direct = submit("TEST_EXEC_DIFF_WARM", "Run git diff --stat · exit 0")
    assert calls == ["terminal_exec"] and direct["provider_rounds"] == 2
    assert diff["exit_code"] == 0 and "review.txt" in diff["output"] and not diff["truncated"]
    calls, old, legacy = submit("TEST_EXEC_LEGACY_DIFF")
    assert calls[:4] == ["terminal_list", "terminal_capture", "terminal_input", "terminal_read"]
    assert legacy["provider_rounds"] == len(calls) + 1 and legacy["provider_rounds"] >= 5
    text = "".join(result["output"]["text"] for result in old[3:])
    assert "review.txt" in text and "1 file changed" in text
    screen.observations.append({"terminal_exec": direct, "legacy_terminal_tools": legacy})

    calls, _, _ = submit("TEST_EXEC_SPLIT")
    assert calls == ["terminal_input"] * 4
    _, [changed], _ = submit("TEST_EXEC_SET")
    _, [state], _ = submit("TEST_EXEC_STATE")
    _, [long], _ = submit("TEST_EXEC_LONG", running=True)
    _, [failed], _ = submit("TEST_EXEC_FAIL", "error[E0061]: fixture failure")
    assert {item["terminal"] for item in [cold, diff, changed, state, long, failed]} == {diff["terminal"]}
    assert state["output"] == "kept:remembered\n" and long["output"] == "START\nEND\n"
    assert failed["exit_code"] == 7 and failed["truncated"]
    assert failed["output"].startswith("checking workspace\n")
    assert "[... output omitted ...]" in failed["output"]
    assert failed["output"].endswith("error[E0061]: fixture failure\n")
    assert " · exit 7" in body(screen) and "checking workspace" not in body(screen)
    _, [background], _ = submit("TEST_EXEC_BACKGROUND")
    assert background["exit_code"] == 0 and background["output"].startswith("now\n")
    marker = cwd / "kept/child-marker"
    until(screen, lambda _: marker.is_file() and marker.read_text() == "alive\n",
          "background writer keeps its stream after the foreground result")
    _, [closed], _ = submit("TEST_EXEC_CLOSE_FIRST")
    assert closed["receipt"]["effect"]["state"] == "applied"
    _, [reopened], _ = submit("TEST_EXEC_DIFF_REOPEN", "Run git diff --stat · exit 0")
    assert reopened["terminal"] != diff["terminal"] and "review.txt" in reopened["output"]
    _, [closed], _ = submit("TEST_EXEC_CLOSE_AUTO")
    assert closed["receipt"]["effect"]["state"] == "applied"
    _, [manual], _ = submit("TEST_EXEC_CREATE_BASH")
    _, [after_manual], _ = submit("TEST_EXEC_DIFF_MANUAL", "Run git diff --stat · exit 0")
    assert manual["terminal"] == after_manual["terminal"] and "review.txt" in after_manual["output"]
    _, [timed_out], _ = submit("TEST_EXEC_TIMEOUT_EXIT", "exit 124")
    assert timed_out["exit_code"] == 124 and timed_out["output"] == "timed out\n"
    _, [fresh], _ = submit("TEST_EXEC_AFTER_TIMEOUT")
    assert fresh["exit_code"] == 0 and fresh["output"] == "new shell\n"
    assert fresh["terminal"] != timed_out["terminal"]
    start = len(records(root))
    screen.send("TEST_EXEC_UNKNOWN\r")
    until(screen, lambda frame: completed(root, "TEST_EXEC_UNKNOWN") and "Fixture complete." in frame,
          "the agent receives the unknown result and continues without Enter")
    recovered = records(root)[start:]
    outcome = [row["result"] for row in recovered if row["kind"] == "outcome"]
    assert [result["effects"].lexeme for result in outcome] == ["1", "2", "1"]
    assert len([row for row in recovered if row["kind"] == "intent"]) == 3
    assert json.loads(outcome[-1]["output"])["output"] == "inspection continued\n"
    resume, = [row for row in recovered if row["kind"] == "resume"]
    assert resume["automatic"] and resume["unknown_operation"] == outcome[1]["operation"]
    assert all(row["kind"] != "pause" for row in recovered)
    rejected, = [row for row in recovered if row["kind"] == "tool_batch_rejected"]
    assert "unknown outcome" in rejected["message"]
    assert (cwd / "recovered-prefix").read_text() == "known\n"
    assert (cwd / "recovered-unknown").read_text() == "partial\n"
    assert not (cwd / "recovered-skipped").exists()
    start = len(records(root))
    screen.send("TEST_EXEC_CANCEL\r")
    until(screen, lambda _: (cwd / "cancel-prefix").is_file(), "foreground command started")
    screen.send(b"\x03")
    until(screen, lambda frame: "Enter continue" in frame, "cancel offers recovery from the saved outcome")
    assert any(row["kind"] == "outcome" and row["result"]["effects"].lexeme == "2"
               for row in records(root)[start:])
    screen.send("TEST_EXEC_CANCEL_RESUME\r")
    until(screen, lambda _: any(row["kind"] == "outcome"
                                and json.loads(row["result"]["output"]).get("output") == "inspection continued\n"
                                for row in records(root)[start:]), "ordinary message runs a command after cancellation")
    assert (cwd / "cancel-prefix").read_text() == "once\n"
    assert not (cwd / "cancel-late").exists()
    local(screen, "/exit")
    return "normal"


def siwc_orchestration(screen, root, cwd):
    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "GPT ready without a network call")
    screen.send(b"\t\t")
    until(screen, lambda _: "Orchestrate" in screen.vt.line(-2), "GPT orchestration mode")
    for attempt, prompt in enumerate(("UNCONFIRMED_FORMAT", "UNCONFIRMED_FORMAT", "UNCONSTRAINED_FORMAT"), start=1):
        def paused_draft():
            rows = records(root)
            drafts = [row["turn"] for row in rows if row["kind"] == "accepted" and row.get("draft")]
            return len(drafts) == attempt and any(
                row["kind"] == "pause" and row["turn"] == drafts[-1]
                and row["diagnostic"] == "siwc_structured_format_unconfirmed"
                for row in rows
            )

        local(screen, "/propose " + prompt)
        until(screen, lambda frame: paused_draft()
              and "ChatGPT did not confirm the strict plan format" in frame
              and "Drafting a plan" not in frame
              and screen.vt.line(-4) == "  › /propose " + prompt, "unconfirmed response rejected and draft restored")
        assert not (root / "home/.ansa/orchestration").exists()
        draft = [row for row in records(root) if row["kind"] == "accepted" and row["text"] == prompt][-1]
        until(screen, lambda _: [line.strip() for line in body(screen).splitlines()].count("> " + prompt) == 1,
              "one chat message even after a repeated planning attempt")
        assert not any(row["kind"] == "done" and row["turn"] == draft["turn"] for row in records(root))
        screen.send(b"\x03")
        until(screen, lambda _: screen.vt.line(-4) == "  ›", "clear failed draft")
        if attempt == 1:
            local(screen, "/sessions")
            until(screen, lambda _: "Resume current request" in popup_text(screen), "paused draft can be resumed")
            screen.send(b"\r")
            until(screen, lambda frame: sum(row["kind"] == "pause" and row["turn"] == draft["turn"]
                                            for row in records(root)) == 2
                  and "ChatGPT did not confirm the strict plan format" in frame
                  and "Drafting a plan" not in frame, "resumed draft can pause again without hiding the error")
        local(screen, "/cancel")
        until(screen, lambda _: "cancelled" in screen.vt.line(-2)
              and any(row["kind"] == "cancel" and row["turn"] == draft["turn"]
                      for row in records(root)), "cancel paused unconfirmed draft")
    local(screen, "/propose UNNAMED_READ_SCOPE")
    until(screen, lambda frame: "Name the read folder in your request" in frame
          and screen.vt.line(-4) == "  › /propose UNNAMED_READ_SCOPE", "the model cannot select an unrelated folder")
    assert completed(root, "UNNAMED_READ_SCOPE"), "strict response is retained as an unapproved draft"
    screen.send(b"\x03")
    until(screen, lambda _: screen.vt.line(-4) == "  ›", "clear the unnamed folder request")
    local(screen, "/propose Inspect Workspace/pet")
    until(screen, lambda frame: "Read folder" in frame and "SIWC_CARBON_PLAN" in frame and "Start" in frame,
          "the read folder and plan are visible before approval")
    selected = str(root / "home/Workspace/pet")
    assert selected in visible(screen), "the approval screen must show the canonical read folder"
    assert not (root / "home/.ansa/orchestration").exists()
    screen.send(b"\r")
    until(screen, lambda frame: "SIWC_CARBON_DONE" in frame and ready(screen, "gpt-6.2-sol"),
          "strict GPT helpers ran their tools and the coordinator answered")
    assert "SIWC_HELPER_DONE" not in body(screen), "helper result leaked into the conversation"
    all_records = records(root)
    assert sum(row["kind"] == "outcome" for row in all_records) == 3
    assert len(list((root / "home/.ansa/sessions").iterdir())) == 3
    assert [row["configuration"]["epoch"]["exact_state"]["settings"]["cwd"]
            for row in all_records if row["kind"] == "init" and "final_format" in row["configuration"]] == [selected, selected]

    handoff, = (row["turn"] for row in records(root) if row.get("handoff") is True)
    until(screen, lambda _: any(row["kind"] == "done" and row["turn"] == handoff for row in records(root))
          and "Tab mode" in screen.vt.line(-2), "coordinator is idle before lock test")
    paint_quiet(screen)

    timed_out = "SYNTHETIC_PLAN_TIMEOUT"
    local(screen, "/propose " + timed_out)
    until(screen, lambda frame: "Plan paused" in body(screen) and "http_timeout" in frame
          and screen.vt.line(-4) == "  › /propose " + timed_out, "a transport timeout is visible next to the request")
    timeout_turn, = (row["turn"] for row in records(root)
                     if row["kind"] == "accepted" and row["text"] == timed_out)
    assert [(row["kind"], row.get("diagnostic")) for row in records(root)
            if row.get("turn") == timeout_turn] == [("accepted", None), ("pause", "http_timeout")]
    screen.send(b"\x13\x03")
    until(screen, lambda _: screen.vt.line(-4) == "  ›", "Ctrl+S cannot freeze the paused composer")
    screen.send(b"/propose AFTER_TIMEOUT\t")
    until(screen, lambda _: screen.vt.line(-2).strip().startswith("Plan ·")
          and screen.vt.line(-4) == "  › /propose AFTER_TIMEOUT", "Tab after a timeout preserves typed text")
    screen.send(b"\r")
    until(screen, lambda _: screen.vt.line(-4) == "  › /propose AFTER_TIMEOUT"
          and "Plan paused" in body(screen), "Enter preserves a new draft while the prior plan can resume")
    assert not any(row.get("text") == "AFTER_TIMEOUT" for row in records(root))
    screen.send(b"\x03")
    until(screen, lambda _: screen.vt.line(-4) == "  ›", "clear the composer before a local command")
    local(screen, "/cancel")
    until(screen, lambda _: "cancelled" in screen.vt.line(-2)
          and any(row["kind"] == "cancel" and row["turn"] == timeout_turn
                  for row in records(root)), "discard the timed out plan explicitly")
    local(screen, "/basic")
    until(screen, lambda _: "Orchestrate" not in screen.vt.line(-2), "switch to work after timeout")
    screen.send(b"AFTER_TIMEOUT\r")
    until(screen, lambda frame: completed(root, "AFTER_TIMEOUT") and "SIWC_CARBON_DONE" in frame
          and "Tab mode" in screen.vt.line(-2) and "Ctrl+C stop" not in screen.vt.line(-2),
          "the next request is sent successfully")
    local(screen, "/orchestrate")
    until(screen, lambda _: "Orchestrate" in screen.vt.line(-2) and "Tab mode" in screen.vt.line(-2),
          "orchestration is idle before holding the auth lock")

    with (root / "home/.ansa/auth/lock").open("rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        local(screen, "/propose Cancel this draft")
        until(screen, lambda _: "Drafting a plan" in screen.vt.line(-1),
              "plan waits in the footer for the shared account lock")
        until(screen, lambda _: "Drafting a plan" in body(screen) and screen.vt.line(-4) == "  ›",
              "planning status is also visible below the request")
        screen.send(b"\x03")
        until(screen, lambda frame: "Drafting a plan" not in frame
              and screen.vt.line(-4) == "  › /propose Cancel this draft", "cancel keeps the pending draft")
        def cancelled_draft():
            rows = records(root)
            request = next((row["turn"] for row in rows if row["kind"] == "accepted"
                            and row["text"] == "Cancel this draft"), None)
            return request and any(row["kind"] == "cancel" and row["turn"] == request for row in rows)

        until(screen, lambda _: cancelled_draft(), "the exact pending draft was cancelled durably")
        screen.send(b"\x03")
        until(screen, lambda _: screen.vt.line(-4) == "  ›" and "cancelled" in screen.vt.line(-2)
              and "Ctrl+C stop" not in screen.vt.line(-2), "the cancelled draft has settled")
        before_login = journals(root)
        local(screen, "/login")
        until(screen, lambda _: "Continue in your browser" in popup_text(screen), "in-chat sign-in starts")
        screen.send(b"\x03")
        until(screen, lambda frame: "ChatGPT sign-in" not in frame, "Ctrl+C cancels sign-in")
        assert journals(root) == before_login
        local(screen, "/exit")
        assert screen.finish()["exit"] == 0, "exit waited for the locked account after cancelling"

    # Remove only the seeded fixture token, then use the actual startup command
    # with a synthetic provider that rejects OAuth discovery before opening a browser.
    (root / "home/.ansa/auth/credentials.json").unlink()
    before = journals(root)
    startup = Pty(screen.child.args[0], root, root / "home", cwd, "siwc-carbon", True)
    try:
        startup.wait("Enter /login to open your browser, or /exit to quit.")
        startup.send("/login\r")
        startup.wait("ChatGPT sign-in failed (fixture_unexpected_exchange)")
        startup.send("/exit\r")
        result = startup.finish()
        assert result["exit"] == 0 and result["termios_restored"] and result["flags_restored"]
        assert journals(root) == before, "startup sign-in did not create an empty conversation"
    finally:
        startup.close()
    return "normal"


def matugen_palette(screen, root, cwd):
    prefs = cwd.parent / ".ansa" / "ui.json"
    import struct
    import zlib

    def chunk(name, payload):
        return struct.pack(">I", len(payload)) + name + payload + struct.pack(">I", zlib.crc32(name + payload))

    (cwd / "palette.png").write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", 16, 16, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress((b"\0" + b"\x26\x7e\xb9" * 16) * 16))
        + chunk(b"IEND", b"")
    )

    def preview(source):
        local(screen, "/theme")
        until(screen, lambda _: "Generate with Matugen" in popup_text(screen), "Matugen in theme picker")
        screen.send(b"\x1b[B" * 12 + b"\r")
        until(screen, lambda _: "Image path or HEX color" in popup_text(screen), "Matugen source")
        screen.send(source + "\r")
        until(screen, lambda _: "Expressive" in popup_text(screen), "Matugen schemes")
        screen.send(b"\x1b[B" * 3 + b"\r")
        until(screen, lambda _: "Contrast from -100" in popup_text(screen), "Matugen contrast")
        screen.send(b"25\r")
        until(screen, lambda _: "Palette preview" in popup_text(screen), "Generated palette")

    preview("#c67ca9")
    assert not prefs.exists()
    escape(screen)
    assert not prefs.exists()
    preview("palette.png")
    screen.send(b"\r")
    until(screen, lambda frame: "Theme Matugen saved" in frame, "Saved Matugen palette")
    saved = json.loads(prefs.read_text())
    assert saved["theme"] == "matugen"
    assert saved["generated"]["colors"]["accent"].startswith("#")
    local(screen, "/exit")
    return "normal"


def pending_plan_clarification_restart(screen, root, cwd):
    # Use a second PTY for the deliberately killed process. Its terminal cannot
    # restore itself after SIGKILL, while both normal sessions still must.
    local(screen, "/exit")
    assert screen.finish()["exit"] == 0
    home = root / "home"
    binary = screen.child.args[0]
    running = start(binary, root, home, cwd)
    screen.additional_screens = [("interrupted", running)]
    (cwd / "first.txt").write_text("first\n")
    (cwd / "second.txt").write_text("second\n")
    hold = cwd / "hold-clarification-decision"
    hold.touch()
    local(running, "/propose ORCHESTRATION_CLARIFICATION_FIXTURE")
    until(running, lambda frame: "[Start]" in frame, "restart fixture plan")
    running.send(b"\r")
    ledgers = home / ".ansa/orchestration"
    def events():
        return [json.loads(path.read_text())["body"]["event"]
                for path in sorted(ledgers.glob("*/*/ledger/event-*.json"))]
    until(running, lambda _: any(e.get("event") == "post" and e["step"] == "first" for e in events()),
          "first approved assignment posted")
    note = "Clarify the first line after restart"
    local(running, "/clarify " + note)
    until(running, lambda _: any(e.get("event") == "clarification" for e in events()),
          "clarification durable before the coordinator responds")
    parent, = [path.name for path in ledgers.iterdir()]
    assert not any(e.get("event") == "coordinator_decision" for e in events())
    assert running.finish(signal.SIGKILL)["exit"] == -signal.SIGKILL
    hold.unlink()
    restored = start(binary, root, home, cwd, argv_extra=["--session", parent])
    screen.additional_screens.append(("resumed", restored))
    local(restored, "/sessions")
    until(restored, lambda frame: "Resume orchestration" in frame, "pending clarification remains resumable")
    restored.send(b"\r")
    until(restored, lambda frame: "Оба помощника завершили проверку" in frame, "resumed plan completes", timeout=12)
    ledger = events()
    assert sum(e.get("event") == "clarification" and e["text"] == note for e in ledger) == 1
    assert sum(e.get("event") == "coordinator_decision" for e in ledger) == 1
    assert [e["step"] for e in ledger if e.get("event") == "bound"] == ["first", "second"]
    assert sum(e["kind"] == "accepted" and e["text"].startswith("Review first fixture file") for e in records(root)) == 1
    local(restored, "/exit")
    assert restored.finish()["exit"] == 0
    return "normal"


def active_plan_clarification(screen, root, cwd):
    (cwd / "first.txt").write_text("first\n")
    (cwd / "second.txt").write_text("second\n")
    screen.send(b"\t" * 4)
    until(screen, lambda _: "Review plan" in screen.vt.line(-2), "Tab selects plan approval mode")
    path_prompt = "/tmp/fixture Inspect this path"
    screen.send(path_prompt + "\r")
    until(screen, lambda frame: "[Start]" in frame and "Refine" in frame, "absolute path stays in Review plan")
    accepted, = [row for row in records(root) if row["kind"] == "accepted" and row["text"] == path_prompt]
    assert accepted["command"].startswith("draft-")
    assert not any(row["kind"] == "intent" for row in records(root))
    escape(screen)
    screen.send("ORCHESTRATION_CLARIFICATION_FIXTURE\r")
    until(screen, lambda frame: "Start" in frame and "Refine" in frame, "clarification plan")
    screen.send(b"\r")
    ledgers = root / "home/.ansa/orchestration"
    def events():
        return [json.loads(path.read_text())["body"]["event"] for path in sorted(ledgers.glob("*/*/ledger/event-*.json"))]

    until(screen, lambda _: any(event.get("event") == "post" and event["step"] == "first" for event in events()), "first step running")
    chat_draft = "Keep this draft in the main chat"
    screen.send(chat_draft)
    open_activity(screen)
    select_result(screen, "Clarify plan")
    screen.send(b"\r")
    until(screen, lambda _: "Enter send" in popup_text(screen), "clarification editor")
    clarification = "Focus the comparison on the first line"
    screen.send(clarification + "\r")
    until(screen, lambda _: "Coordinator receives the clarification" in " ".join(activity_body(screen).split()),
          "clarification status in Activity")
    close_activity(screen)
    until(screen, lambda frame: "Оба помощника завершили проверку" in frame, "parent summary")
    assert chat_draft in screen.vt.line(-4)
    screen.send(b"\x15")
    assert "Coordinator receives the clarification" not in body(screen) and "Work plan" not in body(screen)
    ledger = events()
    accepted, = [i for i, event in enumerate(ledger) if event.get("event") == "clarification" and event["text"] == clarification]
    finished, = [i for i, event in enumerate(ledger) if event.get("event") == "finished" and event["step"] == "first"]
    decided, = [i for i, event in enumerate(ledger) if event.get("event") == "coordinator_decision"]
    second, = [i for i, event in enumerate(ledger) if event.get("event") == "bound" and event["step"] == "second"]
    assert accepted < decided < finished < second
    local(screen, "/exit")
    return "normal"



def stale_capture_batch(screen, root, cwd):
    provider = root / "file-benchmark"
    marker = "independent file result"
    (cwd / "evidence.txt").write_text(marker)

    def request(index):
        path = provider / f"request-{index}.json"
        until(screen, lambda _: path.is_file(), f"model request {index} after stale capture")
        return json.loads(path.read_text())

    def reply(index, items):
        tmp = provider / f"reply-{index}.tmp"
        tmp.write_text(json.dumps(items))
        tmp.rename(tmp.with_suffix(".json"))

    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "Work ready")
    for number, names in enumerate((("terminal_capture", "read_file"), ("read_file", "terminal_capture"))):
        prompt = "Inspect saved output " + str(number)
        screen.send(prompt + "\r")
        index = number * 2
        initial = request(index)
        if number == 0:
            until(screen, lambda frame: re.search(r"[2-9] s this request", frame),
                  "first request's independent clock")
        token = re.search(r"instruction_token is ([a-f0-9]{64})\.", initial["instructions"])[1]
        arguments = {"read_file": {"path": "evidence.txt", "offset": 0, "max_bytes": 1024,
                                   "instruction_token": token},
                     "terminal_capture": {"terminal": "stale_pty", "epoch": 1, "after": 0}}
        items = [{"type": "function_call", "id": f"item_{index}_{n}", "call_id": f"call_{index}_{n}",
                  "namespace": "omh", "name": name, "arguments": json.dumps(arguments[name]),
                  "status": "completed"} for n, name in enumerate(names)]
        reply(index, items)
        following = request(index + 1)
        if number == 0:
            until(screen, lambda frame: re.search(r"0 s this request · awaiting first event · turn [2-9] s", frame),
                  "second silent request starts fresh while the turn keeps its age")
        outputs = {entry["call_id"]: json.loads(entry["output"]) for entry in following["input"]
                   if entry.get("type") == "function_call_output"}
        assert [outputs[item["call_id"]].get("content") if name == "read_file" else
                outputs[item["call_id"]].get("error") for name, item in zip(names, items)] == [
                    marker if name == "read_file" else "terminal_unknown" for name in names]
        reply(index + 1, [{"type": "message", "id": f"final_{index}", "role": "assistant",
                           "status": "completed", "content": [{"type": "output_text", "text": "Inspected."}]}])
        until(screen, lambda _: completed(root, prompt) and "Ctrl+C stop" not in screen.vt.line(-2),
              "both tool results committed and Carbon ready for a fresh turn")
    assert not any(record["kind"] == "pause" for record in records(root))
    local(screen, "/exit")
    return "normal"


def siwc_orchestrate_plus_workflow(screen, root, cwd, restart=False):
    provider = root / "file-benchmark"
    offset = 0
    decisions = 0
    steering = "For the verification step also look for the user's staged line"

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=cwd)

    def request(index):
        nonlocal decisions
        path = provider / f"request-{index + decisions - offset}.json"
        if not path.exists():
            return None
        request = json.loads(path.read_text())
        if "Interpret clarifications for the approved plan" in request["instructions"]:
            assert request["model"] == "gpt-6.2-sol"
            assert steering in json.dumps(request)
            result(index, steering)
            decisions += 1
            return None
        return request

    def get(index):
        received = None

        def capture(_):
            nonlocal received
            received = request(index)
            return received is not None

        until(screen, capture, f"workflow request {index}")
        return received

    def send(index, items):
        pending = provider / f"reply-{index + decisions - offset}.tmp"
        pending.write_text(json.dumps(items))
        pending.rename(pending.with_suffix(".json"))

    def answer(index, text):
        if not isinstance(text, str):
            text = json.dumps(text)
        send(index, [{"type": "message", "id": f"answer-{index}", "role": "assistant",
                      "status": "completed", "content": [{"type": "output_text", "text": text}]}])

    def plan(outcome, summary, steps=(), checks=()):
        return {"schema_version": 1, "requested_outcome": outcome, "summary": summary,
                "steps": list(steps), "checks": [], "command_checks": list(checks),
                "manual_checks": [], "read_folder": None}

    def result(index, summary):
        answer(index, {"status": "completed", "summary": summary, "findings": ["Fixture evidence"]})

    def step(step_id, task, access, depends=()):
        return {"id": step_id, "task": task, "access": access, "paths": ["report.txt"],
                "depends_on": list(depends), "acceptance": "Verified report"}

    report = cwd / "report.txt"
    report.write_text("before fixture\n")
    check = cwd / "check.sh"
    check.write_text("#!/bin/sh\nset -eu\ngrep -q '^after fixture$' report.txt\n")
    check.chmod(0o700)
    git("init", "-q")
    git("add", "report.txt", "check.sh")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@localhost",
        "commit", "-qm", "fixture")
    report.write_text("before fixture\nuser staged edit\n")
    git("add", "report.txt")
    staged = git("diff", "--cached", "--binary")

    until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "SIWC adapter starts Carbon")
    screen.send(b"\t\t")
    until(screen, lambda _: "Orchestrate+" in screen.vt.line(-2), "Plus selected from Work")
    screen.send("Outline a plan only\r")
    configure_plus_roles(screen, pending=True)
    req = get(0)
    assert req["tools"] == [] and req["model"] == "gpt-6.2-sol"
    assert "Outline a plan only" in json.dumps(req)
    answer(0, plan("plan_only", "WORKFLOW_PLAN_ONLY"))
    until(screen, lambda frame: "WORKFLOW_PLAN_ONLY" in frame and ready(screen, "gpt-6.2-sol"),
          "plan returned in the same chat")
    assert not (root / "home/.ansa/orchestration").exists()
    assert len(journals(root)) == 1

    screen.send("Fix and verify the report\r")
    req = get(1)
    assert req["model"] == "gpt-6.2-sol" and req["tools"] == []
    answer(1, plan("implementation", "WORKFLOW_AUTOSTART",
                   [step("edit", "Change the report", "write"),
                    step("verify", "Inspect the completed report", "read", ["edit"])],
                   [{"argv": ["git", "diff", "--check"]}]))
    req = get(2)
    assert req["model"] == "gpt-6.1-sol"
    assert "coordinate this approved run" in json.dumps(req)
    result(2, "SOL_RUN_CONTEXT")
    req = get(3)
    assert req["model"] == "gpt-6.1-sol"
    assert "SOL_RUN_CONTEXT" in json.dumps(req)
    screen.send(steering + "\r")
    until(screen, lambda _: any(event["kind"] == "accepted" and event["text"] == steering
                                for event in records(root)), "steering queued during Sol's turn")
    result(3, "Replace before fixture with after fixture")
    req = get(4)
    assert req["model"] == "gpt-6.2-sol" and req["tools"] == []
    assert "forward-STEP" in req["instructions"] and steering in json.dumps(req)
    answer(4, plan("plan_only", "WORKFLOW_STEERING",
                   [{"id": "forward-verify", "task": steering, "access": "read",
                     "paths": [], "depends_on": [], "acceptance": "Check the staged line"}]))
    req = get(5)
    assert req["model"] == "gpt-6.1-luna"
    assert "Replace before fixture with after fixture" in json.dumps(req)
    assert steering not in json.dumps(req)
    token = re.search(r"instruction_token is ([a-f0-9]{64})\.", req["instructions"])[1]
    send(5, [{"type": "function_call", "id": "workflow-edit", "call_id": "workflow-call",
              "namespace": "omh", "name": "edit_file",
              "arguments": json.dumps({"path": "report.txt", "old_text": "before fixture",
                                       "new_text": "after fixture", "instruction_token": token}),
              "status": "completed"}])
    req = get(6)
    outcomes = [json.loads(entry["output"]) for entry in req["input"]
                if entry.get("type") == "function_call_output"]
    assert len(outcomes) == 1 and outcomes[0]["applied"], outcomes
    def forwarded():
        events = (json.loads(path.read_text())["body"]["event"] for path in
                  (root / "home/.ansa/orchestration").glob("*/*/ledger/event-*.json"))
        return [event for event in events if event["event"] == "clarification"]

    until(screen, lambda _: any(event["text"] == steering for event in forwarded()),
          "Astra's instruction saved for the active run")
    [handoff] = forwarded()
    assert handoff["target"] == "verify" and handoff["source"].startswith("draft-chat-")
    send(6, None)
    def paused(frame):
        request(7)
        return "Orchestration paused" in frame

    until(screen, paused, "provider ended after the saved edit")
    if restart:
        sessions = root / "home/.ansa/sessions"
        parent = next(directory.name for directory in sessions.iterdir()
                      if any(event["kind"] == "accepted" and event["text"] == "Outline a plan only"
                             for event in session_cases.decode({
                                 part.name: part.read_bytes() for part in directory.glob("part-*.log")
                             })))
        original = screen
        local(original, "/exit")
        original.result = original.finish()
        assert original.result["exit"] == 0
        old_wire = root / "wire-before-restart"
        provider.rename(old_wire)
        provider.mkdir()
        offset = 7 + decisions
        size = (110, 44)
        screen = Pty(original.child.args[0], root, root / "home", cwd, "", True, size=size,
                     argv=["--frontend-fixture", str(root), "siwc-carbon", parent])
        screen.vt = Terminal(*size)
        original.additional_screens = [("workflow-reopened", screen)]
        until(screen, lambda _: ready(screen, "gpt-6.2-sol"), "parent reopened")
        local(screen, "/sessions")
        until(screen, lambda frame: "Resume orchestration" in frame, "saved workflow can resume")
        screen.send(b"\r")
    else:
        local(screen, "/retry")
    resumed = get(7)
    repeated = [json.loads(entry["output"]) for entry in resumed["input"]
                if entry.get("type") == "function_call_output"]
    assert repeated == outcomes
    result(7, "REPORT_EDITED")
    req = get(8)
    assert req["model"] == "gpt-6.1-sol" and "REPORT_EDITED" in json.dumps(req)
    result(8, "SOL_ACCEPTED_EDIT")
    req = get(9)
    serialized = json.dumps(req)
    assert req["model"] == "gpt-6.1-sol" and "SOL_ACCEPTED_EDIT" in serialized
    assert steering in serialized
    result(9, "Inspect the verified report and check the staged line")
    req = get(10)
    assert req["model"] == "gpt-6.1-luna"
    assert "check the staged line" in json.dumps(req)
    assert decisions == 1
    result(10, "REPORT_INSPECTED")
    req = get(11)
    assert req["model"] == "gpt-6.1-sol" and "SOL_ACCEPTED_EDIT" in json.dumps(req)
    result(11, "SOL_ACCEPTED_INSPECTION")
    req = get(12)
    assert req["model"] == "gpt-6.2-sol" and "Perform the whole candidate" in json.dumps(req)
    result(12, "ASTRA_ACCEPTED")
    req = get(13)
    assert req["model"] == "gpt-6.2-sol"
    answer(13, "WORKFLOW_CANDIDATE_READY")
    until(screen, lambda frame: "WORKFLOW_CANDIDATE_READY" in frame
          and ready(screen, "gpt-6.2-sol") and "Ctrl+C stop" not in screen.vt.line(-2)
          and any(event["kind"] == "done" and event["turn"].startswith("summary-") for event in records(root)),
          "autostart run reaches final report")

    release, = (root / "home/.ansa/orchestration").glob("*/*/release.json")
    commit = json.loads(release.read_text())["candidate"]
    preimage = "before fixture\nuser staged edit\n"
    assert report.read_text() == preimage
    assert git("diff", "--cached", "--binary") == staged
    drift = preimage + "late local edit\n"
    report.write_text(drift)
    local(screen, f"/apply {release.parent.name} {commit}")
    until(screen, lambda frame: "verified candidate is still available" in " ".join(frame.split()),
          "conflicting local edit leaves the candidate available")
    assert report.read_text() == drift and json.loads(release.read_text())["candidate"] == commit
    assert git("diff", "--cached", "--binary") == staged
    report.write_text(preimage)
    local(screen, f"/apply {release.parent.name} {commit}")
    until(screen, lambda frame: "Verified changes applied" in frame, "candidate applied")
    assert report.read_text() == "after fixture\nuser staged edit\n"
    assert git("diff", "--cached", "--binary") == staged
    screen.send("Prepare a change requiring a separate host command\r")
    req = get(14)
    assert req["model"] == "gpt-6.2-sol"
    answer(14, plan("implementation", "HOST_CHECK_REQUIRES_APPROVAL",
                    [step("edit", "Change the report again", "write")],
                    [{"argv": ["./check.sh"]}]))
    until(screen, lambda frame: "HOST_CHECK_REQUIRES_APPROVAL" in frame and "Start" in frame,
          "host check requires actual approval")
    assert len(list((root / "home/.ansa/orchestration").glob("*/*/ledger"))) == 1
    assert not (provider / f"request-{15 + decisions - offset}.json").exists()
    escape(screen)
    local(screen, "/exit")
    if restart:
        screen.result = screen.finish()
        assert screen.result["exit"] == 0 and screen.result["termios_restored"] and screen.result["flags_restored"]
    return "normal"


def solo_plan_then_work(screen, root, cwd):
    local(screen, "/plan")
    until(screen, lambda _: "Plan" in screen.vt.line(-2), "solo Plan selected")
    planning = "Plan a change to the report"
    screen.send(planning + "\r")
    until(screen, lambda _: completed(root, planning) and "Ctrl+C stop" not in screen.vt.line(-2)
          and ready(screen), "solo plan completed")
    local(screen, "/plan")
    until(screen, lambda _: "Plan" not in screen.vt.line(-2), "return from Plan to Work")
    implementing = "Implement the report change"
    screen.send(implementing + "\r")
    until(screen, lambda _: completed(root, implementing), "same conversation accepted Work")
    assert len(journals(root)) == 1
    assert not (root / "home/.ansa/orchestration").exists()
    planned, implemented = [event for event in records(root) if event["kind"] == "accepted"]
    assert planned["mode"] == "plan" and implemented["mode"] == "basic"
    assert any(item.get("content") == planning for item in implemented["next"]["input"])
    local(screen, "/exit")
    return "normal"


def main():
    cases = [("input-copy-resize", input_and_copy), ("mouse-copy-resize", mouse_copy),
             ("mouse-selection-scroll", selection_scroll),
             ("fork-btw", branches), ("files-terminal-persistence", files_and_terminal),
             ("mouse-history-send-child-escape", mouse_history_send_and_child_escape),
             ("split-source-scroll", split_source_scroll),
             ("markdown-source-preview", markdown_source_preview),
             ("inline-tool-details", inline_tool_details),
             ("slash-completion-help", completion_and_help), ("file-mentions", file_mentions),
             ("new-resume-interrupt", new_resume_and_exit), ("archive-paging-and-slots", archived_conversations),
             ("native-terminal-panel", native_terminal_panel),
             ("model-effort-pair", model_effort_pair),
             ("matugen-palette", matugen_palette),
             ("solo-plan-then-work", solo_plan_then_work),
             ("plan-agent-inherits", plan_agent_inherits),
             ("session-agent-titles-restart", session_agent_titles_restart),
             ("orchestration-direct", orchestration_direct),
             ("async-agent-steering", async_agent_steering),
             *((f"async-agent-{scenario}", lambda *args, scenario=scenario: async_agent_lifecycle(*args, scenario)) for scenario in ("early-final", "pause", "cancel", "exit")),
             ("orchestration-candidate", orchestration_candidate),
             ("orchestration-whitespace-repair", orchestration_whitespace_repair),
             ("orchestration-review-resume", orchestration_review_resume),
             ("orchestration-review-resume-multiple", lambda *a: orchestration_review_resume(*a, True)),
             ("active-plan-clarification", active_plan_clarification),
             ("pending-plan-clarification-restart", pending_plan_clarification_restart),
             ("terminal-interrupt-app-escape", terminal_interrupt_and_app_escape),
             ("terminal-eof-exit", terminal_eof_and_exit),
             ("outer-eof-cleans-terminal", outer_eof_cleans_terminal),
             ("editor-success", lambda *a: editor_case(*a, False)),
             ("editor-cancel", lambda *a: editor_case(*a, True)),
             ("editor-early-exit", editor_early_exit),
             ("editor-stopped", lambda *a: editor_early_exit(*a, True)),
             ("editor-missing", editor_missing), ("normal-exit", normal_exit),
             ("openrouter-orchestration", openrouter_orchestration),
             ("siwc-orchestration", siwc_orchestration),
             ("siwc-orchestration-direct", siwc_orchestration_direct),
             ("siwc-direct-edit-check", siwc_direct_edit_check),
             ("siwc-terminal-exec", siwc_terminal_exec),
             ("siwc-stale-capture-batch", stale_capture_batch),
             ("siwc-terminal-progress", siwc_terminal_progress),
             ("siwc-public-summary", lambda *args: siwc_public_progress(*args, build=False)),
             ("siwc-public-progress", siwc_public_progress),
             ("siwc-shell-colors", siwc_shell_colors),
             ("siwc-orchestrate-plus", siwc_orchestrate_plus),
             ("siwc-orchestrate-plus-workflow", siwc_orchestrate_plus_workflow),
             ("siwc-orchestrate-plus-workflow-restart", lambda *args: siwc_orchestrate_plus_workflow(*args, restart=True)),
             ("siwc-orchestrate-plus-budget", siwc_orchestrate_plus_budget),
             ("siwc-orchestrate-plus-budget-configured", lambda screen, root, cwd: siwc_orchestrate_plus_budget(screen, root, cwd, capped=True)),
             ("siwc-orchestrate-plus-implement", siwc_orchestrate_plus_implement),
             ("siwc-orchestrate-plus-plan-only", siwc_orchestrate_plus_plan_only),
             ("siwc-orchestrate-plus-blocked", siwc_orchestrate_plus_blocked),
             ("siwc-orchestrate-plus-clarification", lambda *args: siwc_orchestrate_plus_blocked(*args, clarify=True)),
             ("siwc-orchestrate-plus-blocked-rejected", lambda *args: siwc_orchestrate_plus_blocked(*args, reject=True))]
    transport_cases = {"siwc-stale-capture-batch", "openrouter-orchestration", "siwc-orchestration", "siwc-orchestration-direct", "siwc-direct-edit-check", "siwc-terminal-exec", "siwc-terminal-progress", "siwc-public-progress", "siwc-public-summary", "siwc-shell-colors",
                       *(name for name, _ in cases if name.startswith("siwc-orchestrate-plus"))}
    legacy_plans = {
        "mouse-history-send-child-escape", "plan-agent-inherits", "session-agent-titles-restart",
        "orchestration-candidate", "orchestration-whitespace-repair",
        "orchestration-review-resume", "orchestration-review-resume-multiple",
        "active-plan-clarification", "pending-plan-clarification-restart",
        "openrouter-orchestration", "siwc-orchestration",
        *(name for name, _ in cases if name.startswith("siwc-orchestrate-plus")
          and not name.startswith("siwc-orchestrate-plus-workflow")),
    }
    parser = argparse.ArgumentParser()
    parser.add_argument("--legacy-plans", action="store_true",
                        help="Exercise the retired proposal UI against a historical binary")
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--case", action="append", choices=[name for name, _ in cases], dest="selected_cases")
    args = parser.parse_args()
    if args.selected_cases and any((name in legacy_plans) != args.legacy_plans
                                   for name in args.selected_cases):
        parser.error("Proposal-era cases require --legacy-plans and a historical binary")
    cases = [(name, case) for name, case in cases if (name in legacy_plans) == args.legacy_plans]
    args.output.mkdir(parents=True, exist_ok=False)
    if args.selected_cases:
        cases = [(name, case) for name, case in cases if name in args.selected_cases]
    else:
        cases = [(name, case) for name, case in cases if name not in transport_cases and not name.startswith("async-agent-")]
    results = []
    for name, case in cases:
        started = time.monotonic()
        with tempfile.TemporaryDirectory(prefix="ansa-m4-", dir="/tmp") as directory:
            root = Path(directory)
            home, cwd = roots(root)
            (home / ".bashrc").write_text("PS1='fixture> '\nHISTFILE=/dev/null\n")
            editor = cwd / "fixture-editor"
            editor.write_text('#!/bin/sh\n[ "$1" = "--" ] && shift\nprintf "\\033[?1049h\\033[?25l\\033[31mEDITOR_READY\\n"\nread answer\nprintf "edited\\n" >> "$1"\n')
            if name == "editor-early-exit":
                editor.write_text('#!/bin/sh\nsleep 30 &\nprintf "%s\\n" "$!" > editor-child.pid\nprintf "early exit contents\\n" > "$2"\nexit 0\n')
            elif name == "editor-stopped":
                editor.write_text('#!/bin/sh\nkill -STOP $$\nprintf resumed > after-stop\n')
            editor.chmod(0o700)
            editor_path = cwd / "does-not-exist" if name == "editor-missing" else editor
            if name in transport_cases:
                home.chmod(0o700)
                cwd.chmod(0o700)
                if name.startswith("siwc-"):
                    seed_siwc(home)
                if name == "siwc-stale-capture-batch" or name.startswith("siwc-orchestrate-plus-workflow"):
                    (root / "file-benchmark").mkdir()
                if name == "siwc-direct-edit-check":
                    (root / "direct-edit-check").touch()
                if name in ("siwc-terminal-exec", "siwc-shell-colors", "siwc-terminal-progress"):
                    (root / "terminal-exec").touch()
                if name == "siwc-orchestration":
                    nested = home / "Workspace/pet/ansa"
                    nested.mkdir(parents=True)
                    (nested / "AGENTS.md").write_text("Follow the fixture instructions.\n" * 600 + "END_NESTED_INSTRUCTIONS\n")
                if name.startswith("siwc-orchestrate-plus"):
                    (root / "orchestration-plus").touch()
                if name == "siwc-orchestrate-plus-budget-configured":
                    directory = home / ".ansa"
                    directory.mkdir(mode=0o700, exist_ok=True)
                    config = directory / "config.json"
                    config.write_text(json.dumps({"schema_version": 1, "tool_calls": 32}))
                    config.chmod(0o600)
                adapter = "openrouter-carbon" if name.startswith("openrouter-") else "siwc-carbon"
                size = (110, 44) if name.startswith("siwc-orchestrate-plus") else (100, 32)
                screen = Pty(str(args.binary.resolve()), root, home, cwd, "", name != "siwc-shell-colors", size=size,
                             argv=["--frontend-fixture", str(root), adapter])
                screen.vt = Terminal(*size)
            else:
                if name.startswith("orchestration-review-resume"):
                    directory = home / ".ansa"
                    directory.mkdir(mode=0o700, exist_ok=True)
                    config = directory / "config.json"
                    rounds = 1 if name.endswith("-multiple") else 2
                    config.write_text(json.dumps({"schema_version": 1, "tool_rounds": rounds, "tool_calls": 4}))
                    config.chmod(0o600)
                screen = start(args.binary.resolve(), root, home, cwd, {"EDITOR": str(editor_path)})
            try:
                normal = case(screen, root, cwd) == "normal"
                result = screen.finish(None if normal else signal.SIGTERM)
                assert result["exit"] == (0 if normal else 143), result["exit"]
                assert result["termios_restored"] and result["flags_restored"], "terminal restoration"
                results.append({"case": name, "passed": True, "exit": result["exit"],
                                "termios_restored": result["termios_restored"], "flags_restored": result["flags_restored"],
                                "duration": time.monotonic() - started})
            except Exception as error:
                results.append({"case": name, "passed": False, "error": repr(error), "duration": time.monotonic() - started})
                if name == "siwc-orchestrate-plus":
                    store = home / ".ansa/orchestration"
                    events = {str(path.relative_to(store)): json.loads(path.read_text())
                              for path in sorted(store.glob("**/event-*.json"))}
                    marker = root / "check-ran"
                    diagnostic = {
                        "ledger_events": events,
                        "check_runs": marker.read_text().splitlines() if marker.is_file() else [],
                    }
                    try:
                        diagnostic["pauses"] = [row for row in records(root) if row["kind"] == "pause"]
                    except (AssertionError, OSError, ValueError) as capture_error:
                        diagnostic["pause_capture_error"] = repr(capture_error)
                    (args.output / (name + ".failure.json")).write_text(
                        json.dumps(diagnostic, ensure_ascii=False, indent=2) + "\n")
                raise
            finally:
                (args.output / (name + ".pty")).write_bytes(screen.raw)
                (args.output / (name + ".journals.json")).write_text(json.dumps(journals(root)) + "\n")
                (args.output / (name + ".screen.txt")).write_text(visible(screen))
                if (trace := root / "plus-requests.jsonl").is_file():
                    (args.output / (name + ".requests.jsonl")).write_bytes(trace.read_bytes())
                (args.output / (name + ".observations.json")).write_text(json.dumps(screen.observations, ensure_ascii=False, indent=2) + "\n")
                (args.output / "report.json").write_text(json.dumps(results, ensure_ascii=False, indent=2) + "\n")
                screen.close()
                for label, extra in getattr(screen, "additional_screens", []):
                    (args.output / (name + "-" + label + ".pty")).write_bytes(extra.raw)
                    (args.output / (name + "-" + label + ".screen.txt")).write_text(visible(extra))
                    (args.output / (name + "-" + label + ".terminal.json")).write_text(json.dumps(getattr(extra, "result", None)) + "\n")
                    extra.close()
    print(json.dumps({"passed": len(results), "cases": [result["case"] for result in results]}))


if __name__ == "__main__":
    main()
