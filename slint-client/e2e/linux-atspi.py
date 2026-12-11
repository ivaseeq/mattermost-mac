#!/usr/bin/env python3
"""Read the real AT-SPI tree and drive only an isolated X11 fixture."""
import argparse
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


def assert_wrap(allowed):
    # The fixture panes are empty. Walk more than twice around their entire
    # control sets in both directions and check every actual AT-SPI target.
    for direction in ("Tab", "shift+Tab"):
        visited = set()
        for _ in range(8):
            press(direction)
            target = focused()
            assert target in allowed, f"{direction} escaped the pane: {target}"
            visited.add(target)
        assert visited == allowed, f"{direction} skipped pane controls: {allowed - visited}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--compact", action="store_true", help="Use a narrow Postroom fixture window")
    args = parser.parse_args()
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
    assert_wrap({
        ("entry", "Search messages"),
        ("push button", "Open a message link"),
        ("push button", "Close message panel"),
    })
    press("Escape")
    expect("push button", "Search messages")
    press("Return")
    expect("entry", "Search messages")
    tab_to(button("Close message panel"), "keyboard Close")
    press("Return")
    expect("push button", "Search messages")

    if args.compact:
        tab_to(button("Inbox"), "compact Inbox")
        press("Return")
    tab_to(button("Followed threads"), "Followed threads button")
    press("Return")
    expect("push button", "Close followed threads")
    until(
        lambda: any(
            node.name == "Refresh followed threads" and node.getState().contains(pyatspi.STATE_ENABLED)
            for node in app_nodes()
        ),
        "Waiting for the followed-thread fixture to settle",
    )
    assert_wrap({
        ("push button", "Close followed threads"),
        ("push button", "Refresh followed threads"),
    })
    press("Escape")
    expect("push button", "Inbox" if args.compact else "Followed threads")

    tab_to(lambda node: node == ("entry", "Message"), "channel composer")
    press("Tab")
    expect("push button", "Attach file")

    if args.compact:
        print("AT-SPI verified compact Search/Inbox focus wrap and return to composer")
        return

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
