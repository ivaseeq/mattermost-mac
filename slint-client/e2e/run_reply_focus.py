"""Prepare and run the reply-focus variant on an approved disposable ARM64 VM."""

import argparse
import json
import os
from pathlib import Path
import re
import tempfile
from threading import Thread

from daily_ax_fixture import DailyEvidenceError, DailyServer
from run_daily_ax import DAILY_DRIVER_STAGES, DailyFailure, diagnostic_failure, failure_phase, failure_with_fixture, run_driver
from run_draft_exit import RunFailed, console_environment, preflight, verified_executable


HERE = Path(__file__).resolve().parent
SCENARIO = "daily-reply-focus"
FOCUS_DRIVER_STAGES = DAILY_DRIVER_STAGES | frozenset(b"""
    focus_resize focus_seed_opener focus_opener focus_open focus_peer_identity focus_thread_baseline focus_compact_panel
    focus_editor focus_draft_write focus_draft_readback focus_peer_reply focus_reply_identity
    focus_reply_visible focus_draft_integrity focus_escape focus_restore_opener focus_restore_window
    focus_restore_thread_close focus_restore_channel focus_restore_opener_missing focus_restore_opener_focus
""".split())
FOCUS_FIELDS = {
    "compactWidthVerified": True,
    "channelTimelineHidden": True,
    "focusedEditorBeforeReply": True,
    "focusedEditorAfterReply": True,
    "exactDraftUnchanged": True,
    "peerReplyVisible": True,
    "escapeFocus": "originalThreadOpener",
}


def prepare(path):
    source = (HERE / "macos.swift").read_text(encoding="utf-8")
    start = "            dailyStage(.threadOpener)\n"
    end = "            dailyStage(.serverReadback)\n"
    composer = "        let composer: AXUIElement\n"
    send = "        dailyStage(.prepareSend)\n"
    answer = "}).map(\\.id) == [answer.id],"
    receipt = '                "scenario": "daily-ax-only", "pid": initialProcess.pid,'
    return_proof = '                "returnInsertedLineBreakWithoutPosting": true, "channelPosts": 1,'
    markers = (composer, send, start, end, answer, receipt, return_proof)
    if any(source.count(marker) != 1 for marker in markers):
        raise RunFailed("The daily driver's reply or receipt boundary changed.")
    if tuple(map(source.index, markers)) != tuple(sorted(map(source.index, markers))):
        raise RunFailed("The daily driver's reply stages are out of order.")
    focus = """            ReplyFocusStage.opener.report()
            let opener = try await until("the visible channel editor and opener of the exact sent post") {
                guard ui.replyFocusChannelEditor(in: focusWindow) != nil else { return nil as AXUIElement? }
                return ui.replyFocusOpener(rootID: root.id, rootText: scenario.sent, in: focusWindow)
            }
            guard ui.find({ $0.named(["Close thread"]) && ui.isAction($0) }) == nil,
                  ui.isCompactReplyFocusWindow(focusWindow),
                  try candidate.verify(running).pid == ui.pid,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid else {
                throw E2EFailure("The verified process is not ready to open the synthetic thread.")
            }
            ReplyFocusStage.open.report()
            try ui.click(opener)
            dailyStage(.threadPanel)
            _ = try await until("the exact root preview and reply editor in the opened panel") {
                ui.dailyThreadPanel(rootText: scenario.sent)
            }
            dailyStage(.peerReply)
            let focusReceipt = try await ui.verifyReplyFocus(
                running: running, peer: peer, scenario: scenario, rootID: root.id, peerUserID: actors.peer,
                window: focusWindow
            )
"""
    source = source[:source.index(start)] + focus + source[source.index(end):]
    editor = """        ReplyFocusStage.resize.report()
        guard let focusCandidate = draftExitCandidate, try focusCandidate.verify(running).pid == ui.pid else {
            throw E2EFailure("The reply-focus window is not the verified process.")
        }
        let focusWindow = try await ui.prepareCompactReplyFocusWindow()
        ReplyFocusStage.seedOpener.report()
        let seededText = "The launch checklist is in this channel. Can you take the smoke tests?"
        let seeded = try await peer.posts(in: scenario.channelID).filter {
            $0.channel_id == scenario.channelID && ($0.root_id ?? "").isEmpty && $0.message == seededText
        }
        guard seeded.count == 1, let seededRoot = seeded.first else {
            throw E2EFailure("The fixture did not identify one seeded channel root.")
        }
        let composer = try await until("the compact channel editor and seeded thread opener", seconds: 8) {
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid,
                  ui.isCompactReplyFocusWindow(focusWindow) else {
                throw E2EFailure("The reply-focus process lost the verified compact window.")
            }
            guard ui.replyFocusOpener(rootID: seededRoot.id, rootText: seededText, in: focusWindow) != nil else {
                return nil as AXUIElement?
            }
            return ui.replyFocusChannelEditor(in: focusWindow)
        }
"""
    source = source[:source.index(composer)] + editor + source[source.index(send):]
    source = source.replace(answer, "}).map(\\.id) == [focusReceipt.answerID],")
    source = source.replace(receipt, f'                "scenario": "{SCENARIO}", "pid": initialProcess.pid,\n'
                                     '                "replyFocus": focusReceipt.evidence,')
    source = source.replace(return_proof, '                "channelPosts": 1,')
    for line in ("        let dailyReturnProbe: String?\n",
                 "            dailyReturnProbe = probe\n", "            dailyReturnProbe = nil\n"):
        if source.count(line) != 1:
            raise RunFailed("The daily driver's Return probe binding changed.")
        source = source.replace(line, "")
    with path.open("x", encoding="utf-8") as output:
        output.write(source + "\n" + (HERE / "reply_focus.swift").read_text(encoding="utf-8"))


def validate_focus_receipt(proof, executable_sha, pid):
    fields = {
        "scenario": SCENARIO, "executableSHA256": executable_sha,
        "channelPosts": 1, "peerRepliesAtExactRoot": 1, "replyVisibleInThread": True, "signedOut": True,
    }
    if (not isinstance(proof, dict) or type(pid) is not int or pid <= 0
            or type(proof.get("pid")) is not int or proof["pid"] != pid
            or any(type(proof.get(key)) is not type(value) or proof[key] != value
                   for key, value in fields.items())):
        raise RunFailed("The driver returned no matching reply-focus receipt.")
    focus = proof.get("replyFocus")
    if (not isinstance(focus, dict) or focus.keys() != FOCUS_FIELDS.keys()
            or any(type(focus[key]) is not type(value) or focus[key] != value
                   for key, value in FOCUS_FIELDS.items())):
        raise RunFailed("The driver did not verify reply focus and Escape.")
    return dict(fields, pid=pid, replyFocus=FOCUS_FIELDS.copy())


def run(args):
    hosted = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
              "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}
    with failure_phase("runner_preflight"):
        if any(os.environ.get(key) != value for key, value in hosted.items()):
            raise RunFailed("Use the disposable GitHub-hosted macOS ARM64 job.")
        for digest in (args.expected_executable_sha256, args.expected_driver_sha256):
            if not re.fullmatch(r"[0-9a-f]{64}", digest):
                raise RunFailed("Expected approved lowercase SHA-256 digests.")
        args.driver = args.driver.resolve(strict=True)
        app = args.app.resolve(strict=True)
        preflight(args)
        verified_executable(app, args.expected_executable_sha256)
    with failure_phase("runner_fixture"), tempfile.TemporaryDirectory(prefix="postroom-reply-focus-") as directory:
        scenario = Path(directory) / "scenario.json"
        server = DailyServer()
        worker = Thread(target=server.serve_forever)
        try:
            worker.start()
        except RuntimeError:
            server.server_close()
            raise
        pid = None
        primary_failure = None
        try:
            fixture = server.fixture
            scenario.write_text(json.dumps(fixture.scenario()), encoding="utf-8")
            env = console_environment(args) | hosted | {
                "MM_TEST_URL": f"http://127.0.0.1:{server.server_port}/",
                "MM_TEST_USER_A": fixture.author["username"],
                "MM_TEST_PASSWORD_A": fixture.password,
                "MM_TEST_TOKEN_A": fixture.token_a,
                "MM_TEST_TOKEN_B": fixture.token_b,
                "MM_TEST_DAILY_ARM_TOKEN": fixture.arm_token,
                "MM_TEST_DAILY_EXECUTABLE_SHA256": args.expected_executable_sha256,
            }
            output, pid = run_driver([args.driver, app, scenario, "--daily-ax-only"], env, stages=FOCUS_DRIVER_STAGES)
            with failure_phase("runner_receipt", pid):
                proof = validate_focus_receipt(json.loads(output), args.expected_executable_sha256, pid)
        except DailyFailure as error:
            primary_failure = error
        finally:
            try:
                with failure_phase("runner_server_drain", pid):
                    server.shutdown()
                    worker.join()
                    server.drain()
            except DailyFailure as error:
                raise failure_with_fixture(primary_failure or error, server.fixture_checks(),
                                           driver_completed=primary_failure is None,
                                           drain_failed=primary_failure is not None) from None
        if primary_failure is not None:
            raise failure_with_fixture(primary_failure, server.fixture_checks(), driver_completed=False) from None
        with failure_phase("runner_server_evidence", pid):
            try:
                proof.update(server.evidence(), driverSHA256=args.expected_driver_sha256)
            except DailyEvidenceError as error:
                raise failure_with_fixture(diagnostic_failure("runner_server_evidence", pid), error.checks,
                                           driver_completed=True) from None
        with failure_phase("runner_summary", pid), args.summary.open("x", encoding="utf-8") as file:
            json.dump(proof, file, sort_keys=True)
            file.write("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("prepare").add_argument("scratch_source", type=Path)
    native = commands.add_parser("run")
    for option in ("app", "driver", "summary", "confirmed-home"):
        native.add_argument(f"--{option}", type=Path, required=True)
    for artifact in ("driver", "executable"):
        native.add_argument(f"--expected-{artifact}-sha256", required=True)
    native.add_argument("--confirmed-uid", type=int, required=True)
    native.add_argument("--confirm-disposable-arm64-vm", action="store_true", required=True)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        if args.command == "prepare":
            prepare(args.scratch_source)
        else:
            run(args)
    except (OSError, RunFailed) as error:
        message = str(error) if isinstance(error, RunFailed) else "Reply-focus setup failed."
        parser.exit(1, f"{message}\n")


if __name__ == "__main__":
    main()
