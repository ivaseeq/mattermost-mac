"""Exercise Mattermost's official desktop handoff without UI or OS association.

This is an intentionally minimal, single-user GitLab-shaped test IdP; never
use it for real authentication. All externally visible ports are loopback.
"""
import http.cookiejar
import http.server
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

CLIENT = "postroom-fixture"
USER = "postroom-identity"


def loopback(port):
    number = int(port)
    if not 1024 <= number <= 65535:
        raise ValueError("Use an unprivileged loopback port")
    return f"http://127.0.0.1:{number}"


def provider(site):
    secret = os.environ["POSTROOM_SSO_PROVIDER_SECRET"]
    callback = site + "/signup/gitlab/complete"
    # Only one fixture principal and no credential reuse outside this test.
    bearer = secrets.token_urlsafe(32)
    codes = {}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def reply(self, status, body=None, location=None):
            encoded = json.dumps(body or {}).encode()
            self.send_response(status)
            if location:
                self.send_header("Location", location)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def do_GET(self):
            uri = urllib.parse.urlsplit(self.path)
            if uri.path == "/oauth/authorize":
                query = urllib.parse.parse_qs(uri.query)
                state = query.get("state", [])
                if query.get("client_id") != [CLIENT] or query.get("response_type") != ["code"] \
                        or query.get("redirect_uri") != [callback] or len(state) != 1:
                    self.reply(400)
                    return
                now = time.monotonic()
                for code in list(codes):
                    if now >= codes[code]:
                        del codes[code]
                if len(codes) >= 16:
                    self.reply(429)
                    return
                code = secrets.token_urlsafe(32)
                codes[code] = now + 60
                self.reply(302, location=callback + "?" + urllib.parse.urlencode({"code": code, "state": state[0]}))
                return
            if uri.path == "/api/v4/user" and secrets.compare_digest(self.headers.get("Authorization", ""), "Bearer " + bearer):
                self.reply(200, {"id": 42, "username": USER, "email": "postroom-identity@example.test", "name": "Synthetic Identity"})
                return
            self.reply(404)

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            if self.path != "/oauth/token" or not 0 < length <= 8192:
                self.reply(400)
                return
            query = urllib.parse.parse_qs(self.rfile.read(length).decode("ascii"))
            client_secret = query.get("client_secret", [""])[0]
            if query.get("client_id") != [CLIENT] or not secrets.compare_digest(client_secret, secret) \
                    or query.get("grant_type") != ["authorization_code"] or query.get("redirect_uri") != [callback]:
                self.reply(400)
                return
            expires = codes.pop(query.get("code", [""])[0], 0)
            if expires < time.monotonic():
                self.reply(400)
                return
            self.reply(200, {"access_token": bearer, "token_type": "bearer"})

    http.server.HTTPServer(("0.0.0.0", 8090), Handler).serve_forever()


class ManualRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):
        return None


def browser():
    return urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                      urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
                                      ManualRedirect())


def request(agent, url, value=None, bearer=None):
    headers = {}
    if value is not None:
        headers["Content-Type"] = "application/json"
    if bearer is not None:
        headers["Authorization"] = "Bearer " + bearer
    req = urllib.request.Request(url, json.dumps(value).encode() if value is not None else None, headers)
    try:
        response = agent.open(req, timeout=10)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        return response.status, response.headers, response.read(1024 * 1024)


def redirect(headers, expected):
    location = headers.get("Location", "")
    target = urllib.parse.urlsplit(location)
    assert urllib.parse.urlunsplit((target.scheme, target.netloc, target.path, "", "")) == expected, "unexpected redirect destination"
    return location, urllib.parse.parse_qs(target.query)


def probe(site, provider_origin):
    agent = browser()
    deadline = time.monotonic() + 110
    while True:
        try:
            status, _, body = request(agent, site + "/api/v4/system/ping")
            if status == 200 and json.loads(body)["status"] == "OK":
                break
        except (OSError, ValueError):
            pass
        if time.monotonic() >= deadline:
            raise RuntimeError("disposable Mattermost did not become ready")
        time.sleep(1)

    def begin():
        session = browser()
        nonce = secrets.token_hex(32)
        status, headers, _ = request(session, site + "/oauth/gitlab/login?" + urllib.parse.urlencode({"desktop_token": nonce}))
        assert status == 302, f"provider login initiation returned HTTP {status}"
        url, _ = redirect(headers, provider_origin + "/oauth/authorize")
        status, headers, _ = request(session, url)
        assert status == 302, "provider did not return a code"
        url, query = redirect(headers, site + "/signup/gitlab/complete")
        return session, nonce, url, query

    session, _, url, query = begin()
    tampered = urllib.parse.urlunsplit(urllib.parse.urlsplit(url)._replace(query=urllib.parse.urlencode({
        "code": query["code"][0], "state": "invalid-fixture-state",
    })))
    status, headers, body = request(session, tampered)
    assert status == 400, f"invalid callback returned HTTP {status}"
    assert "server_token=" not in headers.get("Location", "") and b"server_token=" not in body
    print(f"tampered state: no desktop token (HTTP {status})")
    session, _, url, _ = begin()
    # Provider code exists, but the callback arrives in a browser without the Mattermost cookie.
    status, headers, body = request(browser(), url)
    assert status == 400, f"invalid callback returned HTTP {status}"
    assert "server_token=" not in headers.get("Location", "") and b"server_token=" not in body
    print(f"missing browser correlation cookie: no desktop token (HTTP {status})")

    session, nonce, url, _ = begin()
    status, headers, _ = request(session, url)
    assert status == 307, f"desktop OAuth callback returned HTTP {status}, not handoff"
    _, params = redirect(headers, site + "/login/desktop")
    assert secrets.compare_digest(params["client_token"][0], nonce), "desktop nonce mismatch"
    token = params["server_token"][0]
    assert token and token != nonce
    print("provider callback: matching client nonce and separate server token")

    # Consume the HTTPS/HTTP landing URL as data; no mattermost:// dispatch,
    # cookies from the provider browser, WebView, or installed app are used.
    app = browser()
    exchange = site + "/api/v4/users/login/desktop_token"
    status, headers, body = request(app, exchange, {"token": token})
    assert status == 200, f"desktop credential exchange returned HTTP {status}"
    identity = json.loads(body)
    assert identity["username"] == USER
    credential = headers.get("Token")
    assert credential, "session Token response header absent"
    status, _, body = request(browser(), site + "/api/v4/users/me", bearer=credential)
    assert status == 200 and json.loads(body)["id"] == identity["id"]
    print("desktop token exchange: new bearer authenticates only the synthetic identity")
    time.sleep(1)
    status, _, _ = request(browser(), exchange, {"token": token})
    assert status == 401, f"desktop token replay returned HTTP {status}"
    status, _, _ = request(browser(), site + "/api/v4/users/logout", {}, bearer=credential)
    assert status == 200, f"synthetic logout returned HTTP {status}"
    status, _, _ = request(browser(), site + "/api/v4/users/me", bearer=credential)
    assert status == 401, f"revoked bearer returned HTTP {status}"
    print("repeated desktop token and logged-out bearer rejected")


if __name__ == "__main__":
    site = loopback(os.environ["POSTROOM_SSO_SITE_PORT"])
    if sys.argv[1:] == ["provider"]:
        provider(site)
    elif sys.argv[1:] == ["probe"]:
        probe(site, loopback(os.environ["POSTROOM_SSO_PROVIDER_PORT"]))
    else:
        raise SystemExit("Use provider or probe")
