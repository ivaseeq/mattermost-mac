#!/usr/bin/env python3
"""Read the real AT-SPI tree and drive only an isolated X11 fixture."""
import os
import subprocess
import time

import pyatspi


def xdotool(*args):
    return subprocess.check_output(["xdotool", *args], text=True).strip()


def app_nodes():
    desktop = pyatspi.Registry.getDesktop(0)
    matches = [app for app in desktop if app.name == "postroom"]
    assert len(matches) == 1, "Run exactly one Postroom in the disposable session"

    def descend(node):
        yield node
        for child in node:
            yield from descend(child)

    return list(descend(matches[0]))


def focused():
    active = [
        (node.getRoleName(), node.name)
        for node in app_nodes()
        if node.getState().contains(pyatspi.STATE_FOCUSED)
    ]
    return active[0] if len(active) == 1 else None


def until(predicate, description):
    deadline = time.monotonic() + 6
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.08)
    raise AssertionError(f"{description}: focused={focused()}")


def press(key):
    if xdotool("getwindowfocus", "getwindowname") != "Postroom":
        raise SystemExit("Postroom lost native focus; no keys sent")
    xdotool("key", key)
    time.sleep(0.13)


def expect(role, name):
    until(lambda: focused() == (role, name), f"Expected focus on {role} {name!r}")


def tab_to(predicate, description):
    for _ in range(60):
        if predicate(focused()):
            return
        press("Tab")
    raise AssertionError(f"Tab did not reach {description}")


def button(name):
    return lambda node: node == ("push button", name)


def main():
    if (
        os.environ.get("POSTROOM_ATSPI_FIXTURE") != "1"
        or os.environ.get("XDG_SESSION_TYPE") != "x11"
    ):
        raise SystemExit("Use a disposable Xvfb session only")
    tab_to(button("Search messages"), "Search messages button")
    press("Return")
    expect("entry", "Search messages")
    press("Tab")
    expect("push button", "Open a message link")
    press("Escape")
    expect("push button", "Search messages")

    tab_to(button("Followed threads"), "Followed threads button")
    press("Return")
    expect("push button", "Close followed threads")
    press("Escape")
    expect("push button", "Followed threads")

    tab_to(lambda node: node == ("entry", "Message"), "channel composer")
    press("Tab")
    expect("push button", "Attach file")

    tab_to(
        lambda node: node is not None
        and node[0] == "push button"
        and node[1].startswith("Open thread by "),
        "a synthetic message's thread",
    )
    press("Return")
    tab_to(lambda node: node == ("entry", "Reply message"), "thread composer")
    press("Tab")
    expect("push button", "Attach file to reply")
    buttons = [node.name for node in app_nodes() if node.getRoleName() == "push button"]
    assert buttons.count("Attach file") == 1
    assert buttons.count("Attach file to reply") == 1
    print("AT-SPI observed Search/Inbox focus restoration and distinct composer actions")


if __name__ == "__main__":
    main()
