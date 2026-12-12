#!/usr/bin/env python3
"""Read the real AT-SPI tree and drive only an isolated X11 fixture."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time
from urllib import request
from urllib.parse import urlsplit
from uuid import uuid4

import pyatspi
from gi.repository import GLib
from seed import CHANNEL_AUTHOR_POST, CHANNEL_PEER_POST, RejectRedirect


def xdotool(*args):
    return subprocess.check_output(["xdotool", *args], text=True, timeout=15).strip()


def descend(node):
    yield node
    for index in range(node.childCount):
        child = node.getChildAtIndex(index)
        if child is not None:
            yield from descend(child)


def app_nodes():
    desktop = pyatspi.Registry.getDesktop(0)
    matches = [app for app in desktop if app.name == "postroom"]
    assert len(matches) == 1, "Run exactly one Postroom in the disposable session"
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
        try:
            if predicate():
                return
        except GLib.Error:
            # Rendering a new row can invalidate an AT-SPI object during traversal.
            pass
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


def message_menu_scenario():
    def visible_button(name):
        return any(node.getRoleName() == "push button" and node.name == name for node in app_nodes())

    def post_actions(author, body):
        label = f"More message actions by {author}"
        for text in app_nodes():
            if body not in text.name:
                continue
            item = text.parent
            while item is not None and item.getRoleName() not in ("frame", "application"):
                matches = [row for row in descend(item) if row.getRoleName() == "push button"
                           and row.name == label]
                if len(matches) == 1:
                    return matches[0]
                if matches:
                    break
                item = item.parent
        return None

    def open_menu(author, body):
        until(lambda: post_actions(author, body) is not None, f"Message actions for {author}")
        for _ in range(60):
            if opener_focused(author, body):
                break
            press("Tab")
        else:
            raise AssertionError(f"Tab did not reach the tested message by {author}")
        press("Return")
        until(lambda: visible_button("Save message"), "Message menu opened")

    def opener_focused(author, body):
        try:
            item = post_actions(author, body)
            return item is not None and item.getState().contains(pyatspi.STATE_FOCUSED)
        except GLib.Error:
            return False

    def expect_opener(author, body):
        until(lambda: opener_focused(author, body), f"Focus returned to the message by {author}")

    own = os.environ["MM_TEST_USER_A"]
    open_menu(own, CHANNEL_AUTHOR_POST)
    tab_to(button("Edit message"), "Edit message in the author's menu")
    press("Return")
    until(lambda: visible_button("Save changes") and not visible_button("Save message"),
          "The editor replaced the message menu")
    press("Escape")
    until(lambda: not visible_button("Save changes"), "Escape closed the editor")
    expect_opener(own, CHANNEL_AUTHOR_POST)

    peer = os.environ["MM_TEST_USER_B"]
    open_menu(peer, CHANNEL_PEER_POST)
    assert not visible_button("Edit message") and not visible_button("Delete message…")
    press("Escape")
    expect_opener(peer, CHANNEL_PEER_POST)
    print("PASS packaged X11 message menu opened the editor only for the author")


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


def unread_scenario(scenario_path, outage):
    scenario = json.loads(scenario_path.read_text())
    base = os.environ["MM_TEST_URL"].rstrip("/")
    origin = urlsplit(base)
    if (
        origin.scheme != "http"
        or origin.hostname != "127.0.0.1"
        or origin.username is not None
        or origin.path or origin.query or origin.fragment
    ):
        raise SystemExit("Use the disposable IPv4 loopback fixture.")
    first, second = scenario["channelID"], scenario["alternateID"]
    if any(not re.fullmatch(r"[a-z0-9]{26}", room) for room in (first, second)):
        raise SystemExit("Expected channel IDs from seed.py.")
    opener = request.build_opener(request.ProxyHandler({}), RejectRedirect())

    def api(path, account, body=None):
        headers = {
            "Content-Type": "application/json",
            "Authorization": "Bearer " + os.environ[f"MM_TEST_TOKEN_{account}"],
        }
        data = json.dumps(body).encode() if body is not None else None
        with opener.open(request.Request(f"{base}/api/v4/{path}", data, headers), timeout=5) as result:
            return json.load(result)

    def unread(room):
        return api(f"users/me/channels/{room}/unread", "A")["msg_count"]

    def room_item(label):
        return next(
            (item for item in app_nodes() if item.name == label and item.getRoleName() == "list item"),
            None,
        )

    def center(node):
        bounds = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
        assert bounds.width > 0 and bounds.height > 0, f"{node.name} is off-screen"
        return str(bounds.x + bounds.width // 2), str(bounds.y + bounds.height // 2)

    def point(label):
        until(lambda: room_item(label) is not None, f"Waiting for the {label} channel row")
        node = room_item(label)
        assert node is not None, f"{label} disappeared from the channel list"
        return center(node)

    windows = xdotool("search", "--onlyvisible", "--name", "^Postroom$").splitlines()
    assert len(windows) == 1, "Expected one disposable Postroom window."
    window = windows[0]
    xdotool("windowactivate", "--sync", window)
    second_point = None
    if outage is None:
        second_point = point(scenario["alternate"])
    else:
        search = next(node for node in app_nodes() if node.name == "Channel search")
        xdotool("mousemove", *center(search), "click", "1", "key", "ctrl+a", "type", scenario["channel"])
    xdotool("mousemove", *point(scenario["channel"]), "click", "1")
    until(lambda: unread(first) == 0, "Initial read in the first channel")
    assert unread(second) > 0, "Seed the second channel with an unread peer post."

    def peer_post(room=first):
        marker = f"Unread regression {uuid4().hex}"
        return api("posts", "B", {"channel_id": room, "message": marker})

    def displays(marker):
        return any(marker in node.name for node in app_nodes())

    def count_stays(expected, focused_window, failure):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            assert xdotool("getwindowfocus") == focused_window
            actual = unread(first)
            assert actual == expected, f"{failure} Expected {expected}, got {actual}."
            time.sleep(0.15)

    def background_post(other):
        xdotool("windowactivate", "--sync", other)
        assert xdotool("getwindowfocus") == other
        post = peer_post()
        assert unread(first) == 1, "The peer post must first increment the server counter."
        until(lambda: displays(post["message"]), "Background post rendered")
        count_stays(1, other, "Postroom read a peer post while another window had focus.")
        return post

    def reconnect():
        hold = outage.with_suffix(".hold-history")
        held = hold.with_suffix(".history-observed")
        assert not any(path.exists() for path in (outage, hold, held)), "Use fresh relay markers."
        outage.touch()
        try:
            until(outage.with_suffix(".observed").exists, "Relay closed the old connection")
            until(lambda: displays("Reconnecting"), "Postroom noticed the disconnection")
            missed = peer_post()
            assert unread(first) == 2, "Both peer posts must be unread during the outage."
            hold.touch()
            outage.unlink()
            xdotool("windowactivate", "--sync", window)
            until(held.exists, "Postroom requested fresh history through the restored relay")
            until(lambda: displays("Connected"), "Postroom restored its live connection")
            count_stays(2, window, "Postroom read the channel before backfill returned.")
            hold.unlink()
            until(lambda: displays(missed["message"]), "Backfill rendered the exact missed post")
            until(lambda: unread(first) == 0, "Reading the backfilled history clears the counter")
        finally:
            outage.unlink(missing_ok=True)
            hold.unlink(missing_ok=True)
            held.unlink(missing_ok=True)

    with subprocess.Popen(
        ["xterm", "-title", "Postroom unread focus control", "-geometry", "24x4+0+0"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ) as control:
        try:
            other = xdotool("search", "--sync", "--onlyvisible", "--name", "^Postroom unread focus control$")
            background_post(other)
            if outage is not None:
                reconnect()
                print("Server counters verified the read fence during delayed reconnect backfill.")
                return
            xdotool("windowactivate", "--sync", window)
            until(lambda: unread(first) == 0, "Returning to the first channel clears its counter")
            incoming = background_post(other)
            assert second_point is not None
            xdotool("windowactivate", "--sync", window, "mousemove", *second_point, "click", "1")
            until(lambda: unread(second) == 0, "The newly selected channel is read")
            assert unread(first) == 1, "Activating and switching cleared the previous channel."
            xdotool("mousemove", *point(scenario["channel"]), "click", "1")
            until(lambda: unread(first) == 0, "Revisiting the previous channel clears its counter")

            # Use an independent session for account A, like Mark as Unread
            # on a second client. Keep the latest post unchanged.
            api(f"users/me/posts/{incoming['id']}/set_unread", "A", {})
            count_stays(1, window, "Postroom cleared the external marker in the same visit.")
            peer_post(second)
            assert unread(second) == 1, "The intervening channel must start unread."
            xdotool("mousemove", *second_point, "click", "1", "windowactivate", "--sync", other)
            until(
                lambda: (row := room_item(scenario["alternate"])) is not None
                and row.getState().contains(pyatspi.STATE_SELECTED),
                "Postroom left the first channel",
            )
            assert unread(second) == 1, "The intervening channel was read before returning."
            xdotool(
                "windowactivate", "--sync", window,
                "mousemove", *point(scenario["channel"]), "click", "1",
            )
            until(
                lambda: unread(first) == 0,
                "Returning clears the external marker on the same latest post",
            )
            assert unread(second) == 1, "The intervening channel was never read."
        finally:
            control.terminate()
    print("Server counters verified focus, channel switching, and clearing an external unread marker on return.")


def main():
    parser = argparse.ArgumentParser()
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--compact", action="store_true", help="Use a narrow Postroom fixture window")
    modes.add_argument("--unread", type=Path, help="Check server counters for the seeded scenario")
    modes.add_argument("--message-menu", action="store_true", help="Check editor transition and authorship")
    parser.add_argument("--reconnect-outage", type=Path, help="Outage marker of the private relay")
    args = parser.parse_args()
    if args.reconnect_outage and not args.unread:
        parser.error("--reconnect-outage requires --unread")
    if (
        os.environ.get("POSTROOM_ATSPI_FIXTURE") != "1"
        or os.environ.get("XDG_SESSION_TYPE") != "x11"
    ):
        raise SystemExit("Use a disposable Xvfb session only")
    if args.unread:
        unread_scenario(args.unread, args.reconnect_outage)
        return
    if args.message_menu:
        message_menu_scenario()
        return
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
