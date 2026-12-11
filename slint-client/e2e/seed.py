"""Create a small, synthetic workspace scenario on the loopback fixture."""
import json
import os
import re
from uuid import uuid4
from urllib import request
from urllib.parse import urlsplit


class RejectRedirect(request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def main():
    base = os.environ["MM_TEST_URL"].rstrip("/")
    origin = urlsplit(base)
    if (
        origin.scheme not in ("http", "https")
        or origin.hostname not in ("localhost", "127.0.0.1", "::1")
        or origin.username is not None
        or origin.password is not None
        or origin.path
        or origin.query
        or origin.fragment
    ):
        raise SystemExit("Use a disposable loopback Mattermost fixture.")

    opener = request.build_opener(request.ProxyHandler({}), RejectRedirect())
    account = os.environ["MM_TEST_TOKEN_A"]
    peer = os.environ["MM_TEST_TOKEN_B"]
    peer_id = os.environ["MM_TEST_USER_ID_B"]
    team_id = os.environ["MM_TEST_TEAM"]
    if any(not re.fullmatch(r"[a-z0-9]{26}", value) for value in (peer_id, team_id)):
        raise SystemExit("Expected IDs from integration/fixture.py.")

    def api(path, token=None, body=None):
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        post = json.dumps(body).encode() if body is not None else None
        with opener.open(request.Request(f"{base}/api/v4/{path}", post, headers), timeout=12) as response:
            return json.load(response), response.headers

    def create_room(name, label):
        room, _ = api("channels", account, {
            "name": name, "display_name": label, "team_id": team_id, "type": "O",
        })
        api(f"channels/{room['id']}/members", account, {"user_id": peer_id})
        return room["id"]

    def post(room_id, token, text):
        payload, _ = api("posts", token, {"channel_id": room_id, "message": text})
        return payload["id"]

    ping, headers = api("system/ping")
    if ping.get("status") != "OK":
        raise SystemExit("The fixture did not report ready.")
    other, _ = api("users/me", peer)
    if other.get("id") != peer_id:
        raise SystemExit("The peer token belongs to a different user.")

    suffix = uuid4().hex[:6]
    channel = f"Coastal Launch {suffix}"
    alternate = f"Design Notes {suffix}"
    if os.environ.get("MM_TEST_LAYOUT_ONLY") == "1":
        channel = f"Coastal Launch · Release Readiness and Preview Review {suffix}"
    channel_id = create_room(f"coastal-launch-{suffix}", channel)
    alternate_id = create_room(f"design-notes-{suffix}", alternate)
    first = post(channel_id, account, "The launch checklist is in this channel. Can you take the smoke tests?")
    post(channel_id, peer, "Yes. I'll run the smoke tests against our preview workspace this afternoon.")
    post(alternate_id, peer, "The reading notes are ready. Keep follow-up questions in this channel.")

    # Confirm the other account can open the exact synthetic channel and message.
    before, _ = api(f"channels/{channel_id}/posts?per_page=10", peer)
    if first not in before.get("posts", {}):
        raise SystemExit("The peer cannot read the seeded conversation.")

    print(json.dumps({
        "serverVersion": headers.get("X-Version-Id"),
        "channel": channel,
        "channelID": channel_id,
        "search": channel,
        "alternate": alternate,
        "alternateID": alternate_id,
        "sent": f"The launch checklist is ready for review. ({suffix})",
        "reply": f"I reviewed the checklist. The smoke tests passed. ({suffix})",
        "draft": f"I'll add the handover notes before tomorrow's review. ({suffix})",
    }, indent=2))


if __name__ == "__main__":
    main()
