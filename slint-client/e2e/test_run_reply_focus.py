import tempfile
import unittest
from pathlib import Path

from run_daily_ax import DAILY_DRIVER_STAGES, driver_diagnostics
from run_reply_focus import FOCUS_DRIVER_STAGES, FOCUS_FIELDS, HERE, SCENARIO, RunFailed, prepare, validate_focus_receipt


class ReplyFocusTests(unittest.TestCase):
    def test_channel_search_requires_complete_unambiguous_evidence_before_one_press(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Driver.swift"
            prepare(path)
            source = path.read_text(encoding="utf-8")
        search = source.split("private static func openDailyChannel(", 1)[1]
        search, suffix = search.split("try ui.click(exactTarget)", 1)
        for guard in (
            "windows.count == 1",
            "guard pending.isEmpty else",
            "guard inputs.count <= 1, alternate.count <= 1, targets.count <= 1",
            "CFEqual(current.window, baseline.window) && CFEqual(current.input, input)",
            "return CFEqual(focused, input)",
            "beforeWrite = sample(), sameField(beforeWrite), exactFocus()",
            "return focused && matchesFilter(current) ? true : nil",
            "guard let beforePress = sample() else { throw changed }",
            "guard matchesFilter(beforePress), beforePress.alternate.isEmpty",
            "beforePress.targets.count == 1",
            "CFEqual(exactTarget, target)",
            "let window = currentWindow(), CFEqual(window, baseline.window)",
        ):
            self.assertIn(guard, search)
        self.assertNotIn("ui.click(", search)
        self.assertNotIn("ui.key(", search)
        self.assertNotIn("ui.fill(", search)
        self.assertTrue(suffix.lstrip().startswith("}"))
        self.assertEqual(source.count("try ui.click(exactTarget)"), 1)
        self.assertIn("try await openDailyChannel(ui, searchNames: searchNames, scenario: scenario)", source)
        self.assertLess(source.index("try await openDailyChannel(ui,"),
                        source.index("dailyStage(.channelHistory)"))

    def test_scratch_driver_keeps_the_real_send_and_unique_peer_readback(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Driver.swift"
            prepare(path)
            source = path.read_text(encoding="utf-8")
        markers = (
            "let focusWindow = try await ui.prepareCompactReplyFocusWindow()",
            "ui.replyFocusOpener(rootID: seededRoot.id, rootText: seededText, in: focusWindow) != nil",
            "try await ui.fill(composer, scenario.sent)",
            "try await peer.armDailySend(token: armToken)",
            "try ui.click(send)",
            "guard ui.replyFocusChannelEditor(in: focusWindow) != nil",
            "ui.replyFocusOpener(rootID: root.id, rootText: scenario.sent, in: focusWindow)",
            "                  ui.isCompactReplyFocusWindow(focusWindow),",
            "try ui.click(opener)",
            "let focusReceipt = try await ui.verifyReplyFocus(",
            "}).map(\\.id) == [focusReceipt.answerID],",
            '"replyFocus": focusReceipt.evidence',
        )
        self.assertEqual([source.index(marker) for marker in markers],
                         sorted(source.index(marker) for marker in markers))
        self.assertEqual(source.count("let answer = try await peer.dailyReply("), 1)
        self.assertNotIn("dailyStage(.returnProbeMode)", source)
        self.assertNotIn('"returnInsertedLineBreakWithoutPosting": true', source)

    def test_driver_stages_are_complete_and_scoped_to_focus(self):
        swift = (HERE / "reply_focus.swift").read_bytes()
        stages = set(re.findall(rb'case \w+ = "(focus_[a-z_]+)"', swift))
        self.assertEqual(stages, FOCUS_DRIVER_STAGES - DAILY_DRIVER_STAGES)
        prefix = b"POSTROOM_DAILY_STAGE="
        for stage in stages:
            output = prefix + b"identity\nPOSTROOM_DAILY_VERIFIED_PID=42\n" + prefix + stage + b"\n"
            self.assertEqual(driver_diagnostics(output, FOCUS_DRIVER_STAGES), (stage.decode(), 42))
            self.assertEqual(driver_diagnostics(output), ("identity", 42))
            self.assertEqual(driver_diagnostics(output[:-1], FOCUS_DRIVER_STAGES), ("identity", 42))

    def test_compact_thread_only_needs_channel_opener_before_open_and_after_escape(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Driver.swift"
            prepare(path)
            source = path.read_text(encoding="utf-8")
        helper = source.split("    func verifyReplyFocus(", 1)[1]
        while_open, after_escape = helper.split("try key(53)", 1)
        self.assertIn("dailyThreadPanel(rootText: scenario.sent)", while_open)
        self.assertIn("guard channelTimelineHidden(), dailyThreadPanel", while_open)
        self.assertIn("guard channelTimelineHidden(), let current = replyEditor()", while_open)
        self.assertIn("try assertDraft(editor, draft)", while_open)
        self.assertNotRegex(while_open, r"(?:rootOpener|replyFocusOpener)\(")
        self.assertIn("guard replyEditor() == nil, replyFocusChannelEditor(in: window) != nil,", after_escape)
        self.assertIn("replyFocusOpener(rootID: rootID, rootText: scenario.sent, in: window)", after_escape)
        self.assertIn("exactFocus(restored)", after_escape)

    def test_requires_focus_receipt_and_verified_pid(self):
        digest = "a" * 64
        receipt = {
            "scenario": SCENARIO, "pid": 42, "executableSHA256": digest,
            "channelPosts": 1,
            "peerRepliesAtExactRoot": 1, "replyVisibleInThread": True, "signedOut": True,
            "replyFocus": FOCUS_FIELDS.copy(),
        }
        self.assertEqual(validate_focus_receipt(receipt, digest, 42), receipt)
        for wrong in (
            dict(receipt, scenario="daily-ax-only"),
            dict(receipt, pid=43),
            dict(receipt, replyFocus=dict(FOCUS_FIELDS, compactWidthVerified=False)),
            dict(receipt, replyFocus=dict(FOCUS_FIELDS, channelTimelineHidden=False)),
            dict(receipt, replyFocus=dict(FOCUS_FIELDS, focusedEditorAfterReply=False)),
            dict(receipt, replyFocus=dict(FOCUS_FIELDS, exactDraftUnchanged=1)),
            dict(receipt, replyFocus=dict(FOCUS_FIELDS, escapeFocus="channelEditor")),
        ):
            with self.subTest(wrong=wrong), self.assertRaises(RunFailed):
                validate_focus_receipt(wrong, digest, 42)
import re
