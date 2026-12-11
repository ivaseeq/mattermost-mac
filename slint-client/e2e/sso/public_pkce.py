"""Pinned public-client OAuth proof, not Postroom's production login path."""

import base64
import hashlib
import http.server
import json
import os
import secrets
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
                self.send_response(current[0].receive(urllib.parse.parse_qs(uri.query)))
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


def probe(site, provider_origin):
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
            "is_trusted": True, "is_public": True,
        }, bearer=admin)
        assert status == 201, f"fixture administrator registration returned HTTP {status}"
        application = json.loads(data)
        client = application["id"]
        assert application.get("client_secret", "") == ""

        attempt = Transaction(site)
        challenge = base64.urlsafe_b64encode(hashlib.sha256(attempt.verifier.encode("ascii")).digest()).decode().rstrip("=")
        params = {
            "client_id": client, "redirect_uri": callback, "response_type": "code",
            "state": attempt.state, "code_challenge": challenge, "code_challenge_method": "S256",
        }
        for variant in (dict(params, redirect_uri=other_port),
                        {k: v for k, v in params.items() if not k.startswith("code_challenge")},
                        dict(params, code_challenge_method="plain")):
            status, headers, _ = request(agent, add_query(auth, variant))
            location = urllib.parse.urlsplit(headers.get("Location", ""))
            assert "code" not in urllib.parse.parse_qs(location.query) and status >= 300
            assert not location.netloc or location.netloc == urllib.parse.urlsplit(site).netloc
        print("public authorization: unregistered port, missing challenge and plain PKCE rejected")

        status, headers, _ = request(agent, add_query(auth, params))
        assert status == 302, f"PKCE authorization returned HTTP {status}"
        target, query = redirect(headers, callback)
        assert query["state"] == [attempt.state]
        assert query.get("iss", [site]) == [site]
        active[0] = attempt

        invalid = {
            **query,
            "state": ["wrong-state"],
        }
        assert request(browser(), callback + "?" + urllib.parse.urlencode(invalid, doseq=True))[0] == 400
        wrong_issuer = {**query, "iss": ["unexpected-issuer"]}
        assert request(browser(), callback + "?" + urllib.parse.urlencode(wrong_issuer, doseq=True))[0] == 400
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
        print("loopback receiver: wrong state/issuer, expired/cancelled receiver and callback replay rejected")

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
        status, _, user = request(browser(), site + "/api/v4/users/me", bearer=result["access_token"])
        assert status == 200 and json.loads(user)["id"] == identity
        status, result = token_request(exchange, token_args)
        assert status == 400 and "access_token" not in result
        print("token exchange: correct S256 authenticates the synthetic account; code reuse rejected")


if __name__ == "__main__":
    probe(loopback(os.environ["POSTROOM_SSO_SITE_PORT"]), loopback(os.environ["POSTROOM_SSO_PROVIDER_PORT"]))
