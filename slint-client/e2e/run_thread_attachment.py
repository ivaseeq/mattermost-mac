"""One native thread attachment on a verified package in a disposable ARM64 VM."""

import argparse
import json
import os
from pathlib import Path
import re
import tempfile
from threading import Thread

from run_daily_ax import DAILY_DRIVER_STAGES, DailyFailure, failure_phase, run_driver
from run_draft_exit import RunFailed, console_environment, preflight, verified_executable
from thread_attachment_fixture import AttachmentServer, attachment_clock_ns


HERE = Path(__file__).resolve().parent
SCENARIO = "thread-attachment"
STAGES = DAILY_DRIVER_STAGES | frozenset(b"""
    attachment_root attachment_panel attachment_selection attachment_send attachment_arm attachment_channel_draft
    attachment_panel_press attachment_panel_open_disabled attachment_directory attachment_directory_field
    attachment_directory_confirm attachment_open_disabled attachment_open_press
    attachment_history_channel_unconfirmed attachment_history_post_unconfirmed
    attachment_peer_root_read attachment_fixture_file
""".split())
PROOF = {"scenario": SCENARIO, "channelDraftVisible": True, "channelDraftOnDisk": True}
HOOK = "        let composer: AXUIElement\n"
HISTORY = '''        _ = try await ui.wait("seeded channel history") {
            $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
        }
'''
BRANCH = """        if dailyAXOnly {
            guard let actors = dailyActors, let candidate = draftExitCandidate, let initialProcess,
                  let armToken = dailyArmToken else {
                throw E2EFailure("The attachment fixture has no verified process or actors.")
            }
            let rootID = try required("MM_TEST_ATTACHMENT_ROOT")
            let rootText = try required("MM_TEST_ATTACHMENT_ROOT_TEXT")
            FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=attachment_peer_root_read\\n".utf8))
            let roots = try await peer.posts(in: scenario.channelID).filter {
                $0.id == rootID && $0.channel_id == scenario.channelID &&
                    ($0.root_id ?? "").isEmpty && $0.message == rootText && $0.user_id == actors.author
            }
            guard roots.count == 1 else { throw E2EFailure("Expected the exact seeded root.") }
            FileHandle.standardError.write(Data("POSTROOM_DAILY_STAGE=attachment_fixture_file\\n".utf8))
            guard let path = verifiedThreadAttachmentFile(try required("MM_TEST_ATTACHMENT_FILE"),
                      scratch: (args[2] as NSString).deletingLastPathComponent) else {
                throw E2EFailure("Expected the exact seeded root and private fixture file.")
            }
            func verifyAttachmentProcess() throws {
                guard try candidate.verify(running).pid == initialProcess.pid, ui.pid == initialProcess.pid,
                      NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid else {
                    throw E2EFailure("The verified attachment process lost focus or identity.")
                }
            }
            guard let port = base.port else { throw E2EFailure("Missing fixture port.") }
            let installation = "http://127.0.0.1:\\(port)/"
            let draftPath = ["drafts-v1", draftExitStorageKey("account", [installation, actors.author]),
                             draftExitStorageKey("draft", [scenario.channelID])]
            let pressStartedNs = try await ui.sendThreadAttachment(rootID: rootID, rootText: rootText, file: path,
                                              reply: scenario.reply, channelDraft: scenario.draft,
                                              verify: verifyAttachmentProcess,
                                              armSend: { try await peer.armDailySend(token: armToken) })
            dailyStage(.quit)
            try verifyAttachmentProcess()
            try ui.key(12, flags: .maskCommand)
            _ = try await until("the verified attachment process to exit", seconds: 15) {
                running.isTerminated ? true : nil
            }
            guard try readDraftExitFile(draftPath) == Data(scenario.draft.utf8) else {
                throw E2EFailure("The channel draft was not saved at the exact disk address.")
            }
            let receipt: [String: Any] = [
                "scenario": "thread-attachment", "pid": initialProcess.pid,
                "executableSHA256": initialProcess.sha256,
                "channelDraftVisible": true, "channelDraftOnDisk": true,
                "pressStartedNs": pressStartedNs,
            ]
            print(String(decoding: try JSONSerialization.data(withJSONObject: receipt), as: UTF8.self))
            dailyStage(.complete)
            return
        }
"""


def prepare(path):
    source = (HERE / "macos.swift").read_text(encoding="utf-8")
    if source.count(HOOK) != 1 or source.count(HISTORY) != 1:
        raise RunFailed("The scratch driver's entry point changed.")
    history = "        do {\n" + "".join("    " + line for line in HISTORY.splitlines(keepends=True)) + """        } catch {
            ui.reportAttachmentHistoryFailure(channel: scenario.channel)
            throw error
        }
"""
    with path.open("x", encoding="utf-8") as output:
        output.write(source.replace(HISTORY, history).replace(HOOK, BRANCH + HOOK))
        for filename in ("reply_focus.swift", "thread_attachment_selection.swift",
                         "thread_attachment_clock.swift", "thread_attachment.swift"):
            output.write("\n" + (HERE / filename).read_text(encoding="utf-8"))


def validate_receipt(raw, digest, pid, started_ns, returned_ns):
    expected = dict(PROOF, executableSHA256=digest, pid=pid)
    proof = json.loads(raw)
    press_started_ns = proof.get("pressStartedNs") if isinstance(proof, dict) else None
    if (type(pid) is not int or pid <= 0 or not isinstance(proof, dict)
            or proof.keys() != expected.keys() | {"pressStartedNs"}
            or type(press_started_ns) is not int or not started_ns <= press_started_ns <= returned_ns
            or any(type(proof[key]) is not type(value) or proof[key] != value for key, value in expected.items())):
        raise RunFailed("The driver returned no matching attachment receipt.")
    return expected, press_started_ns


def run(args):
    hosted = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
              "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}
    with failure_phase("runner_preflight"):
        if any(os.environ.get(key) != value for key, value in hosted.items()):
            raise RunFailed("Use the disposable GitHub-hosted macOS ARM64 job.")
        if any(not re.fullmatch(r"[a-f0-9]{64}", digest)
               for digest in (args.expected_executable_sha256, args.expected_driver_sha256)):
            raise RunFailed("Expected approved lowercase SHA-256 digests.")
        args.driver = args.driver.resolve(strict=True)
        args.app = args.app.resolve(strict=True)
        preflight(args)
        verified_executable(args.app, args.expected_executable_sha256)
    with tempfile.TemporaryDirectory(prefix="postroom-thread-attachment-") as directory:
        server = AttachmentServer()
        worker = Thread(target=server.serve_forever)
        worker.start()
        pid = None
        driver_failure = None
        try:
            with failure_phase("runner_fixture"):
                root = Path(directory).resolve()
                fixture = server.fixture
                file = root / fixture.filename
                file.write_bytes(fixture.payload)
                scenario = root / "scenario.json"
                scenario.write_text(json.dumps(fixture.scenario()), encoding="utf-8")
                env = console_environment(args) | hosted | {
                    "MM_TEST_URL": f"http://127.0.0.1:{server.server_port}/",
                    "MM_TEST_USER_A": fixture.author["username"],
                    "MM_TEST_PASSWORD_A": fixture.password,
                    "MM_TEST_TOKEN_A": fixture.token_a,
                    "MM_TEST_TOKEN_B": fixture.token_b,
                    "MM_TEST_ATTACHMENT_ROOT": fixture.root,
                    "MM_TEST_ATTACHMENT_ROOT_TEXT": fixture.root_text,
                    "MM_TEST_ATTACHMENT_FILE": str(file),
                    "MM_TEST_DAILY_ARM_TOKEN": fixture.arm_token,
                    "MM_TEST_DAILY_EXECUTABLE_SHA256": args.expected_executable_sha256,
                }
            started_ns = attachment_clock_ns()
            try:
                output, pid = run_driver([args.driver, args.app, scenario, "--daily-ax-only"], env, stages=STAGES)
            except DailyFailure as error:
                driver_failure = error
                raise
            returned_ns = attachment_clock_ns()
            with failure_phase("runner_receipt", pid):
                proof, press_started_ns = validate_receipt(output, args.expected_executable_sha256, pid,
                                                          started_ns, returned_ns)
            with failure_phase("runner_peer_readback", pid):
                server.verify_peer_read()
        finally:
            try:
                with failure_phase("runner_server_drain", pid):
                    server.shutdown()
                    worker.join()
                    server.drain()
            finally:
                if driver_failure is not None:
                    observed = json.dumps(server.history_checks(), sort_keys=True, separators=(",", ":"))
                    raise DailyFailure(f"{driver_failure} History checks: {observed}.") from None
        with failure_phase("runner_server_evidence", pid):
            server.verify_attempts()
        with failure_phase("runner_send_order", pid):
            server.verify_press_order(press_started_ns)
            proof.update(uploadAttempts=1, replyPostAttempts=1, sendArmedExactlyOnce=True, independentPeerRead=True,
                         exactRoot=True, postObservedAfterPressStarted=True, driverSHA256=args.expected_driver_sha256)
        with failure_phase("runner_summary", pid), args.summary.open("x", encoding="utf-8") as output:
            json.dump(proof, output, sort_keys=True)
            output.write("\n")


if __name__ == "__main__":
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
        parser.exit(1, (str(error) if isinstance(error, RunFailed) else "Attachment scenario setup failed.") + "\n")
