import unittest

from audit_active_pilot import audit


class ActivePilotAuditTest(unittest.TestCase):
    def check(self, cycle, offset, *, transition=None, witness=None, positive=None):
        in_thread = offset == 11
        channel = "A" if offset in (17, 19) else "B"
        event = {
            "kind": "peer", "cycle": cycle, "offset": offset,
            "room": "thread" if in_thread else channel,
            "accepted": 1, "last_negative": 15, "positive": positive,
        }
        events = [event]
        for value in (transition, witness):
            if value:
                row, kind, trigger = value
                events.append({"cycle": row, "kind": kind, "trigger_min": trigger, "positive": 20})
        receipts = {channel: {"receipts": [{
            "id": "synthetic-id", "marker": f"ACTIVE-{cycle:02d}-{offset:02d}", "thread": in_thread,
        }]}}
        return audit(events, receipts)["posts"][0]

    def test_closed_thread_is_not_a_live_timeout(self):
        entry = self.check(1, 11, transition=(1, "thread-close", 12), witness=(2, "thread-open", 40))
        self.assertEqual(entry["status"], "destination_changed")
        self.assertTrue(entry["later_ax_witness"])

    def test_last_channel_observation_can_keep_full_window(self):
        self.assertEqual(self.check(16, 19)["status"], "unresolved_in_same_view")

    def test_context_boundary(self):
        self.assertEqual(self.check(7, 13)["status"], "unresolved_in_same_view")
        self.assertEqual(self.check(8, 13)["status"], "outside_anchored_history_page")
        self.assertEqual(
            self.check(8, 15, transition=(8, "channel-A", 14))["status"], "destination_changed"
        )

    def test_overlay_overlap_is_separate_even_for_a_hit(self):
        self.assertEqual(
            self.check(1, 3, transition=(1, "thread-open", 14))["status"],
            "overlay_and_context_changed",
        )
        self.assertEqual(
            self.check(1, 3, transition=(1, "thread-open", 14), positive=16)["status"],
            "seen_after_thread_open_dispatch",
        )


if __name__ == "__main__":
    unittest.main()
