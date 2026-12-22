#!/usr/bin/env python3
"""A tiny mock of Google's and GitHub's OAuth endpoints, for tests only.

It checks what a real provider checks: the redirect URI, single-use codes
and the PKCE S256 verifier. Point the backend at it with:

    GOOGLE_AUTH_URL=http://127.0.0.1:9099/google/authorize
    GOOGLE_TOKEN_URL=http://127.0.0.1:9099/google/token
    GOOGLE_USERINFO_URL=http://127.0.0.1:9099/google/userinfo
    GITHUB_AUTH_URL=http://127.0.0.1:9099/github/authorize
    GITHUB_TOKEN_URL=http://127.0.0.1:9099/github/token
    GITHUB_API_URL=http://127.0.0.1:9099/github/api

Who "signs in" is chosen per request with the authorize URL's extra query
parameters `as_sub`, `as_email`, `as_verified` (default: a fixed test user),
so tests can model several people. Standard library only.

    python3 scripts/mock_oauth.py [port]
"""
import base64
import hashlib
import json
import secrets
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlencode, urlparse

CODES = {}   # code -> {provider, redirect_uri, challenge, client_id, person}
TOKENS = {}  # access token -> person


def s256(verifier: str) -> str:
    return base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write("mock-oauth: " + fmt % args + "\n")

    def send_json(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        url = urlparse(self.path)
        q = {k: v[0] for k, v in parse_qs(url.query).items()}
        parts = url.path.strip("/").split("/")
        provider = parts[0] if parts else ""

        if len(parts) == 2 and parts[1] == "authorize":
            if q.get("response_type") != "code" or q.get("code_challenge_method") != "S256" or not q.get("code_challenge"):
                return self.send_json(400, {"error": "invalid_request", "detail": "PKCE S256 required"})
            person = {
                "sub": q.get("as_sub", "1001"),
                "email": q.get("as_email", "tester@example.com"),
                "verified": q.get("as_verified", "1") == "1",
                "name": q.get("as_name", "Test Person"),
            }
            code = secrets.token_urlsafe(24)
            CODES[code] = {
                "provider": provider,
                "redirect_uri": q["redirect_uri"],
                "challenge": q["code_challenge"],
                "client_id": q.get("client_id"),
                "person": person,
            }
            target = q["redirect_uri"] + "?" + urlencode({"code": code, "state": q.get("state", "")})
            self.send_response(302)
            self.send_header("Location", target)
            self.end_headers()
            return

        token = (self.headers.get("Authorization") or "").removeprefix("Bearer ").strip()
        person = TOKENS.get(token)
        if person is None:
            return self.send_json(401, {"message": "Bad credentials"})
        if provider == "google" and parts[1:] == ["userinfo"]:
            return self.send_json(200, {
                "sub": person["sub"], "email": person["email"], "email_verified": person["verified"],
                "name": person["name"], "picture": None,
            })
        if provider == "github" and parts[1:] == ["api", "user"]:
            return self.send_json(200, {"id": int(person["sub"]), "login": "tester" + person["sub"], "name": person["name"], "avatar_url": None})
        if provider == "github" and parts[1:] == ["api", "user", "emails"]:
            return self.send_json(200, [{"email": person["email"], "primary": True, "verified": person["verified"]}])
        return self.send_json(404, {"error": "not_found"})

    def do_POST(self):
        url = urlparse(self.path)
        parts = url.path.strip("/").split("/")
        if len(parts) != 2 or parts[1] != "token":
            return self.send_json(404, {"error": "not_found"})
        length = int(self.headers.get("Content-Length") or 0)
        form = {k: v[0] for k, v in parse_qs(self.rfile.read(length).decode()).items()}
        grant = CODES.pop(form.get("code", ""), None)  # single use
        if grant is None or grant["provider"] != parts[0]:
            return self.send_json(400, {"error": "invalid_grant"})
        if form.get("redirect_uri") != grant["redirect_uri"] or form.get("client_id") != grant["client_id"]:
            return self.send_json(400, {"error": "invalid_grant", "detail": "redirect_uri or client_id mismatch"})
        if not form.get("client_secret"):
            return self.send_json(401, {"error": "invalid_client"})
        if s256(form.get("code_verifier", "")) != grant["challenge"]:
            return self.send_json(400, {"error": "invalid_grant", "detail": "PKCE verifier mismatch"})
        access = secrets.token_urlsafe(24)
        TOKENS[access] = grant["person"]
        return self.send_json(200, {"access_token": access, "token_type": "bearer"})


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 9099
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
