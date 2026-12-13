"""Pinned public-client OAuth proof, not Postroom's production login path."""

import base64
import hashlib
import http.server
import json
import os
import secrets
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from contextlib import contextmanager
from dataclasses import dataclass, field

from sso import USER, browser, loopback, redirect, request

CALLBACK = "/postroom-fixture/callback"


@dataclass
class Transaction:
    issuer: str
    state: str = field(default_factory=lambda: secrets.token_urlsafe(32))
    verifier: str = field(default_factory=lambda: secrets.token_urlsafe(32))
    expires: float = field(default_factory=lambda: time.monotonic() + 60)
    active: bool = True
    code: str | None = None

    def authorization(self, client, callback):
        digest = hashlib.sha256(self.verifier.encode("ascii")).digest()
        return {
            "client_id": client, "redirect_uri": callback, "response_type": "code",
            "state": self.state, "code_challenge_method": "S256",
            "code_challenge": base64.urlsafe_b64encode(digest).decode().rstrip("="),
        }

    def receive(self, query):
        if not self.active or time.monotonic() >= self.expires:
            return 410
        state = query.get("state", [])
        if len(state) != 1 or not secrets.compare_digest(state[0], self.state):
            return 400
        if "iss" in query and query["iss"] != [self.issuer]:
            return 400
        codes = query.get("code", [])
        if "error" in query or len(codes) != 1 or not codes[0]:
            self.active = False
            return 400
        self.code = codes[0]
        self.active = False
        return 200


@contextmanager
def listener():
    current = [None]

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            uri = urllib.parse.urlsplit(self.path)
            if (uri.scheme or uri.netloc or uri.path != CALLBACK
                    or self.headers.get("Host") != f"127.0.0.1:{self.server.server_port}"):
                self.send_response(404)
            elif current[0] is None:
                self.send_response(410)
            else:
                self.send_response(current[0].receive(urllib.parse.parse_qs(uri.query, keep_blank_values=True)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

    with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield loopback(server.server_port) + CALLBACK, current
        finally:
            server.shutdown()
            worker.join()


def add_query(url, params):
    return url + "?" + urllib.parse.urlencode(params)


def bootstrap_browser(site, provider_origin):
    deadline = time.monotonic() + 110
    while True:
        try:
            status, _, data = request(browser(), site + "/api/v4/system/ping")
            if status == 200 and json.loads(data)["status"] == "OK":
                break
        except (OSError, ValueError):
            pass
        if time.monotonic() >= deadline:
            raise RuntimeError("disposable Mattermost did not become ready")
        time.sleep(1)

    agent = browser()
    status, headers, _ = request(agent, site + "/oauth/gitlab/login")
    assert status == 302, f"provider login initiation returned HTTP {status}"
    url, _ = redirect(headers, provider_origin + "/oauth/authorize")
    status, headers, _ = request(agent, url)
    assert status == 302, f"provider authorization returned HTTP {status}"
    url, _ = redirect(headers, site + "/signup/gitlab/complete")
    status, headers, _ = request(agent, url)
    assert status == 307, f"provider callback returned HTTP {status}"
    landing = urllib.parse.urlsplit(urllib.parse.urljoin(site, headers.get("Location", "")))
    canonical = urllib.parse.urlsplit(site)
    assert (landing.scheme, landing.netloc) == (canonical.scheme, canonical.netloc)
    status, _, body = request(agent, site + "/api/v4/users/me")
    user = json.loads(body)
    assert status == 200 and user["username"] == USER and "system_admin" in user["roles"].split()
    # The first user on this brand-new synthetic instance is its administrator.
    token = headers.get("Token")
    if not token:
        from http.cookies import SimpleCookie
        cookies = SimpleCookie()
        for value in headers.get_all("Set-Cookie", []):
            cookies.load(value)
        token = cookies["MMAUTHTOKEN"].value
    return agent, user["id"], token


def token_request(endpoint, args):
    item = urllib.request.Request(endpoint, urllib.parse.urlencode(args).encode("ascii"),
                                  {"Content-Type": "application/x-www-form-urlencoded"})
    agent = browser()
    try:
        response = agent.open(item, timeout=10)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        return response.status, json.loads(response.read(1024 * 1024))


def probe(site, provider_origin, client_probe=None):
    agent, identity, admin = bootstrap_browser(site, provider_origin)
    status, _, data = request(browser(), site + "/.well-known/oauth-authorization-server")
    metadata = json.loads(data)
    auth = site + "/oauth/authorize"
    exchange = site + "/oauth/access_token"
    assert status == 200 and metadata["issuer"] == site
    assert metadata["authorization_endpoint"] == auth and metadata["token_endpoint"] == exchange
    assert "S256" in metadata["code_challenge_methods_supported"]

    with listener() as (callback, active), listener() as (other_port, _):
        status, _, data = request(browser(), site + "/api/v4/oauth/apps", {
            "name": "Postroom public fixture", "homepage": site, "callback_urls": [callback],
            "is_trusted": False, "is_public": True,
        }, bearer=admin)
        assert status == 201, f"fixture administrator registration returned HTTP {status}"
        application = json.loads(data)
        client = application["id"]
        assert not application["is_trusted"] and not application.get("client_secret")
        assert application["callback_urls"] == [callback]

        attempt = Transaction(site)
        params = attempt.authorization(client, callback)
        for variant in (dict(params, redirect_uri=other_port),
                        {k: v for k, v in params.items() if not k.startswith("code_challenge")},
                        dict(params, code_challenge_method="plain")):
            status, headers, _ = request(agent, add_query(auth, variant))
            location = urllib.parse.urlsplit(headers.get("Location", ""))
            assert "code" not in urllib.parse.parse_qs(location.query) and status >= 300
            assert not location.netloc or location.netloc == urllib.parse.urlsplit(site).netloc
        print("public authorization: unregistered port, missing challenge and plain PKCE rejected")

        status, headers, _ = request(agent, add_query(auth, params))
        assert status == 200 and headers.get_content_type() == "text/html" and not headers.get("Location")
        # Simulate the authorization page's Allow action with the fixture user's session.
        status, _, data = request(browser(), auth, params, bearer=admin)
        assert status == 200, f"fixture consent returned HTTP {status}"
        target, query = redirect({"Location": json.loads(data)["redirect"]}, callback)
        print("consent: untrusted public client received HTML, simulated Allow returned a redirect")
        assert query["state"] == [attempt.state]
        assert "iss" not in query, "Reassess issuer support for this pinned server"
        active[0] = attempt

        # Mattermost Web's denial redirect lacks state. Never correlate it by guesswork.
        for invalid in ({"error": ["access_denied"]}, {**query, "state": ["wrong-state"]},
                        {**query, "state": [attempt.state, ""]}, {**query, "iss": ["unexpected-issuer"]}):
            target_url = callback + "?" + urllib.parse.urlencode(invalid, doseq=True)
            assert request(browser(), target_url)[0] == 400
            assert attempt.code is None and attempt.active

        # Exercise a closed/cancelled and timed-out receiver without ever
        # putting an authorization code through a token exchange for them.
        active[0] = Transaction(site, state=attempt.state, active=False)
        assert request(browser(), target)[0] == 410 and active[0].code is None
        active[0] = Transaction(site, state=attempt.state, expires=time.monotonic() - 1)
        assert request(browser(), target)[0] == 410 and active[0].code is None
        active[0] = attempt
        assert request(browser(), target)[0] == 200 and attempt.code
        assert request(browser(), target)[0] == 410
        print("loopback receiver: missing, duplicate or wrong state, wrong issuer, expiry, cancellation and replay rejected")

        token_args = {
            "client_id": client, "redirect_uri": callback, "grant_type": "authorization_code",
            "code": attempt.code, "code_verifier": attempt.verifier,
        }
        for variant in (dict(token_args, code_verifier=secrets.token_urlsafe(32)),
                        {k: v for k, v in token_args.items() if k != "code_verifier"},
                        dict(token_args, redirect_uri=other_port)):
            status, value = token_request(exchange, variant)
            assert status == 400 and "access_token" not in value
        status, result = token_request(exchange, token_args)
        assert status == 200 and result.get("access_token")
        assert not result.get("refresh_token")
        first_token = result["access_token"]
        status, _, user = request(browser(), site + "/api/v4/users/me", bearer=first_token)
        assert status == 200 and json.loads(user)["id"] == identity
        assert result["expires_in"] > 0 and result["token_type"].lower() == "bearer"
        status, _, teams = request(browser(), site + "/api/v4/users/me/teams", bearer=first_token)
        assert status == 200 and isinstance(json.loads(teams), list)
        status, result = token_request(exchange, token_args)
        assert status == 400 and "access_token" not in result
        print("token exchange: correct S256 authenticates the synthetic account; code reuse rejected")

        def app_sessions():
            status, _, data = request(browser(), site + "/api/v4/users/me/sessions", bearer=admin)
            assert status == 200, f"session list returned HTTP {status}"
            return [row["id"] for row in json.loads(data)
                    if row["is_oauth"] and row["props"].get("oauth_app_id") == client]

        sessions = app_sessions()
        assert len(sessions) == 1
        print("session: OAuth bearer reads /users/me and /users/me/teams, one matching OAuth session")

        if client_probe:
            grant = {"port": urllib.parse.urlsplit(site).port, "user_id": identity, "access_token": first_token}
            subprocess.run([client_probe], input=json.dumps(grant).encode(), env={}, timeout=60, check=True)
            assert app_sessions() == sessions

        # A new authorization with independent state and S256 proof, same registered app.
        again = Transaction(site)
        active[0] = again
        repeat = again.authorization(client, callback)
        repeat["prompt"] = "consent"
        status, headers, _ = request(agent, add_query(auth, repeat))
        assert status == 302, f"repeat authorization returned HTTP {status}"
        target, _ = redirect(headers, callback)
        assert request(browser(), target)[0] == 200 and again.code and again.code != attempt.code
        status, second = token_request(exchange, dict(token_args, code=again.code, code_verifier=again.verifier))
        assert status == 200 and not second.get("refresh_token")
        assert secrets.compare_digest(first_token, second["access_token"]) and app_sessions() == sessions
        print("consent: prompt=consent still returned 302, same bearer and OAuth session")


if __name__ == "__main__":
    probe(loopback(os.environ["POSTROOM_SSO_SITE_PORT"]), loopback(os.environ["POSTROOM_SSO_PROVIDER_PORT"]),
          sys.argv[1] if len(sys.argv) == 2 else None)
