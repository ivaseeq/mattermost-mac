import unittest

from https_startup_gate import verify_dns_reauth


class DNSReauthEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.journal = [
            ("me", "a"), ("login", "b"), ("me", "b"), ("me", "a"),
            ("expired", "a"), ("renew", "a"), ("renewed-protected-read", "a"),
            ("renewed-me", "a"),
        ]

    def test_password_login_needs_no_client_me_when_identity_is_read_independently(self):
        verify_dns_reauth(self.journal, 1)

    def test_every_required_stage_is_reported_from_a_partial_journal(self):
        for index, missing in (
            (4, "expired_before_renew=0"), (5, "renew_count=0"),
            (6, "renewed_app_reads=0"), (7, "renewed_me_checks=0"),
        ):
            with self.subTest(missing=missing):
                events = self.journal[:index] + self.journal[index + 1:]
                with self.assertRaisesRegex(RuntimeError, missing) as error:
                    verify_dns_reauth(events, 1)
                for label in ("renew_count", "expired_before_renew", "renewed_app_reads", "renewed_me_checks"):
                    self.assertIn(label, str(error.exception))

    def test_expiry_after_renewal_and_me_under_old_token_do_not_count(self):
        self.journal[4], self.journal[5] = self.journal[5], self.journal[4]
        self.journal[-1] = ("me", "a")
        with self.assertRaisesRegex(RuntimeError, "expired_before_renew=0.*renewed_me_checks=0"):
            verify_dns_reauth(self.journal, 1)

    def test_two_renewals_are_rejected(self):
        self.journal.insert(6, ("renew", "a"))
        with self.assertRaisesRegex(RuntimeError, "renew_count=2"):
            verify_dns_reauth(self.journal, 1)
