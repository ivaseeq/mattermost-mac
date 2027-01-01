import http.client
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from outbox_thread_fixture import OutboxFixture, OutboxServer, RelayHandler, UpstreamHandler, verify
from run_outbox_thread import PROOF, RunFailed, receipt, serving


def request(server, method, path, token, body=None):
    connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
    try:
        connection.request(method, path, body=body, headers={"Authorization": f"Bearer {token}"})
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


class OutboxThreadTests(unittest.TestCase):
    def test_committed_reply_is_hidden_from_author_until_verified_reopen(self):
        for duplicate, recover in ((False, True), (True, True), (False, False)):
            with self.subTest(duplicate=duplicate, recover=recover), TemporaryDirectory() as scratch:
                f = OutboxFixture(Path(scratch))
                with (
                    serving(OutboxServer(f, UpstreamHandler)) as upstream,
                    serving(OutboxServer(f, RelayHandler, upstream.server_port)) as relay,
                ):
                    self.assertEqual(request(upstream, "POST", "/__daily/arm", f.arm_token, b"")[0], 204)
                    payload = json.dumps(dict(channel_id=f.channel, root_id=f.root, message=f.reply_text,
                                              file_ids=[], pending_post_id="exact-synthetic",
                                              props={"postroom_pending_id": "exact-synthetic"}))
                    with self.assertRaises(http.client.RemoteDisconnected):
                        request(relay, "POST", "/api/v4/posts", f.token_a, payload)
                    self.assertTrue(f.dropped.wait(5))
                    with f.ack.open("r") as file:
                        ack = json.load(file)
                    thread = f"/api/v4/posts/{f.root}/thread"
                    status, payload_b = request(upstream, "GET", thread, f.token_b)
                    self.assertEqual(status, 200)
                    self.assertEqual(set(json.loads(payload_b)["posts"]), {f.root, ack["id"]})
                    for route in (thread, f"/api/v4/channels/{f.channel}/posts"):
                        status, hidden = request(relay, "GET", route, f.token_a)
                        self.assertEqual(status, 200)
                        self.assertNotIn(ack["id"], json.loads(hidden)["posts"])
                    self.assertEqual(request(relay, "GET", f"/api/v4/posts/{ack['id']}", f.token_a)[0], 404)
                    f.reopened.touch(exist_ok=False)
                    status, visible = request(relay, "GET", thread, f.token_a)
                    self.assertEqual(status, 200)
                    self.assertEqual(json.loads(visible), json.loads(payload_b))
                    if recover:
                        route = f"/api/v4/channels/{f.channel}/posts?per_page=60"
                        status, history = request(relay, "GET", route, f.token_a)
                        self.assertEqual(status, 200)
                        self.assertEqual(json.loads(history)["posts"][ack["id"]],
                                         json.loads(payload_b)["posts"][ack["id"]])
                    if duplicate:
                        self.assertEqual(request(relay, "POST", "/api/v4/posts", f.token_a, payload)[0], 403)
                if duplicate or not recover:
                    with self.assertRaises(ValueError):
                        verify(upstream, relay)
                else:
                    verify(upstream, relay)

    def test_same_pid_or_missing_recovery_evidence_does_not_pass(self):
        proof = dict(PROOF, executableSHA256="a" * 64, oldPID=42, newPID=43)
        self.assertEqual(receipt(json.dumps(proof), 42, "a" * 64), proof)
        for wrong in (dict(proof, newPID=42), dict(proof, confirmedWithoutRetry=False),
                      dict(proof, pendingSurvivedFirstQuit=1), dict(proof, private="not allowed")):
            with self.assertRaises(RunFailed):
                receipt(json.dumps(wrong), 42, "a" * 64)
