#!/usr/bin/env python3
"""End-to-end sign-in checks against a running backend and scripts/mock_oauth.py.

    python3 scripts/e2e_auth.py [backend_base] [public_url]

Defaults: backend http://127.0.0.1:5056, public URL http://localhost:8080.
Exits non-zero on the first failed check. Standard library only.
"""
import json
import secrets
import sys
import urllib.error
import urllib.request
from http.cookies import SimpleCookie
from urllib.parse import urlencode, urlparse

API = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:5056"
PUBLIC = sys.argv[2] if len(sys.argv) > 2 else "http://localhost:8080"
PASSED = 0
# Fresh people every run, so the script can be re-run against one database.
RUN = secrets.token_hex(3)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def call(method, url, cookies=None, headers=None, body=None):
    h = dict(headers or {})
    if cookies:
        h["Cookie"] = "; ".join(f"{k}={v}" for k, v in cookies.items())
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=h)
    try:
        res = OPENER.open(req, timeout=20)
    except urllib.error.HTTPError as e:
        res = e
    raw = res.read()
    try:
        parsed = json.loads(raw) if raw else None
    except ValueError:
        parsed = raw.decode(errors="replace")
    return res.status, res.headers, parsed


def check(name, ok, detail=""):
    global PASSED
    if not ok:
        print(f"FAIL  {name}  {detail}")
        sys.exit(1)
    PASSED += 1
    print(f"ok    {name}")


def to_api(location):
    """The backend redirects to PUBLIC_URL/api/...; in tests talk to it directly."""
    u = urlparse(location)
    return API + u.path + ("?" + u.query if u.query else "")


def sign_in(provider, next_path="/app", person=None, cookies=None, link=False):
    q = {"next": next_path}
    if link:
        q["link"] = "1"
    status, h, _ = call("GET", f"{API}/api/auth/{provider}/start?{urlencode(q)}", cookies=cookies)
    check(f"{provider} start redirects", status == 302, status)
    auth = h["Location"]
    check(f"{provider} start sends PKCE S256", "code_challenge_method=S256" in auth and "state=" in auth)
    if person:
        auth += "&" + urlencode(person)
    status, h, _ = call("GET", auth)
    check(f"{provider} mock authorizes", status == 302, status)
    callback = h["Location"]
    status, h, _ = call("GET", to_api(callback), cookies=cookies)
    jar = {}
    for line in h.get_all("Set-Cookie") or []:
        c = SimpleCookie(line)
        for k, m in c.items():
            jar[k] = m.value
    return status, h.get("Location", ""), jar, callback, h.get_all("Set-Cookie") or []


def main():
    status, _, body = call("GET", f"{API}/api/auth/providers")
    check("providers configured", status == 200 and body["google"] and body["github"], body)

    status, _, body = call("GET", f"{API}/api/auth/me")
    check("me without a session is 200 with data null", status == 200 and body["data"] is None, (status, body))
    status, _, _ = call("GET", f"{API}/api/auth/profile")
    check("account endpoints without a session are 401", status == 401, status)

    status, loc, jar, callback, raw_cookies = sign_in("google", "/app/reports?tab=2", {"as_sub": f"g-ada-{RUN}", "as_email": f"ada-{RUN}@example.com"})
    check("callback redirects back to next", status == 302 and loc == PUBLIC + "/app/reports?tab=2", (status, loc))
    session_name = next((k for k in jar if k.endswith("blocra_session")), None)
    check("session cookie set", session_name is not None and "blocra_csrf" in jar, jar.keys())
    session_line = next(l for l in raw_cookies if session_name + "=" in l)
    check("session cookie is HttpOnly + SameSite=Lax", "HttpOnly" in session_line and "SameSite=Lax" in session_line, session_line)

    status, h, _ = call("GET", to_api(callback))
    check("callback can't be replayed", status == 302 and "/auth?error=" in h.get("Location", "") and not h.get_all("Set-Cookie"), h.get("Location"))

    cookies = {session_name: jar[session_name], "blocra_csrf": jar["blocra_csrf"]}
    status, _, me = call("GET", f"{API}/api/auth/me", cookies=cookies)
    check("me returns the account", status == 200 and me["data"]["user"]["email"] == f"ada-{RUN}@example.com", me)
    check("onboarding pending for a new account", me["data"]["needs_onboarding"] is True)
    check("google identity listed", [i["provider"] for i in me["data"]["identities"]] == ["google"])

    status, _, _ = call("POST", f"{API}/api/auth/onboarding", cookies=cookies, body={"heard_about": "Friend"})
    check("unsafe request without CSRF header is 403", status == 403, status)
    status, _, _ = call("POST", f"{API}/api/auth/onboarding", cookies=cookies, headers={"X-CSRF-Token": "wrong"}, body={"heard_about": "Friend"})
    check("wrong CSRF token is 403", status == 403, status)
    good = {"X-CSRF-Token": jar["blocra_csrf"]}
    status, _, _ = call("POST", f"{API}/api/auth/onboarding", cookies=cookies, headers={**good, "Origin": "https://evil.example"}, body={"heard_about": "Friend"})
    check("cross-site origin is 403 even with the token", status == 403, status)
    status, _, _ = call("POST", f"{API}/api/auth/onboarding", cookies=cookies, headers={**good, "Origin": PUBLIC}, body={"heard_about": "Friend"})
    check("onboarding saved with CSRF + own origin", status == 200, status)
    _, _, me = call("GET", f"{API}/api/auth/me", cookies=cookies)
    check("onboarding no longer pending", me["data"]["needs_onboarding"] is False)

    # Link GitHub to the same account.
    status, loc, jar2, _, _ = sign_in("github", "/app/settings", {"as_sub": str(int(RUN, 16) * 10 + 1), "as_email": f"ada-gh-{RUN}@example.com"}, cookies=cookies, link=True)
    check("link redirects to settings", status == 302 and loc.endswith("/app/settings"), (status, loc))
    cookies = {session_name: jar2[session_name], "blocra_csrf": jar2["blocra_csrf"]}
    _, _, me = call("GET", f"{API}/api/auth/me", cookies=cookies)
    check("github linked", sorted(i["provider"] for i in me["data"]["identities"]) == ["github", "google"], me["data"]["identities"])

    # Someone else's GitHub sign-in with Ada's address but unverified: new account.
    _, _, jar3, _, _ = sign_in("github", "/app", {"as_sub": str(int(RUN, 16) * 10 + 2), "as_email": f"ada-{RUN}@example.com", "as_verified": "0"})
    other = {session_name: jar3[session_name]}
    _, _, me3 = call("GET", f"{API}/api/auth/me", cookies=other)
    check("unverified email does not join Ada's account", me3["data"]["user"]["id"] != me["data"]["user"]["id"], me3)

    # Open redirects are refused.
    status, loc, _, _, _ = sign_in("google", "https://evil.example/x", {"as_sub": f"g-ada-{RUN}", "as_email": f"ada-{RUN}@example.com"})
    check("external next falls back to /app", loc == PUBLIC + "/app", loc)

    h = {"X-CSRF-Token": cookies["blocra_csrf"]}
    status, _, _ = call("DELETE", f"{API}/api/auth/identities/github", cookies=cookies, headers=h)
    check("unlink github", status == 200, status)
    status, _, body = call("DELETE", f"{API}/api/auth/identities/google", cookies=cookies, headers=h)
    check("can't unlink the last sign-in method", status == 400, (status, body))

    status, _, _ = call("POST", f"{API}/api/auth/logout", cookies=cookies, headers=h)
    check("logout", status == 200, status)
    status, _, body = call("GET", f"{API}/api/auth/me", cookies=cookies)
    check("revoked session no longer works", status == 200 and body["data"] is None, (status, body))
    status, _, _ = call("GET", f"{API}/api/auth/profile", cookies=cookies)
    check("revoked session gets 401 on account endpoints", status == 401, status)

    # Admin: only people whose verified email is in ADMIN_EMAILS (CI and the
    # local run use admin-e2e@example.com).
    _, _, jar4, _, _ = sign_in("github", "/app/admin", {"as_sub": str(int(RUN, 16) * 10 + 3), "as_email": "admin-e2e@example.com"})
    admin = {session_name: jar4[session_name]}
    status, _, body = call("GET", f"{API}/api/admin/signups", cookies=admin)
    check("admin sees sign-up sources", status == 200 and body["data"]["total_users"] >= 3, (status, body))
    check("sign-up question answers are counted", any(r["value"] == "Friend" for r in body["data"]["heard_about"]), body["data"]["heard_about"])
    status, _, _ = call("GET", f"{API}/api/admin/signups", cookies=other)
    check("non-admin gets 403 from admin endpoints", status == 403, status)
    status, _, _ = call("GET", f"{API}/api/admin/signups")
    check("anonymous gets 401 from admin endpoints", status == 401, status)

    status, _, _ = call("POST", f"{API}/api/auth/login", body={"email": "a@b.co", "password": "x"})
    check("password login is gone", status == 404, status)
    status, _, _ = call("POST", f"{API}/api/admin/login", body={"password": "x"})
    check("shared admin password login is gone", status == 404, status)

    status, h, _ = call("GET", f"{API}/api/health")
    check("security headers", h.get("X-Content-Type-Options") == "nosniff" and h.get("X-Frame-Options") == "DENY" and "frame-ancestors 'none'" in (h.get("Content-Security-Policy") or ""), dict(h))
    status, h, _ = call("OPTIONS", f"{API}/api/auth/me", headers={"Origin": "https://evil.example", "Access-Control-Request-Method": "GET"})
    check("CORS refuses foreign origins", h.get("Access-Control-Allow-Origin") is None, dict(h))

    print(f"\n{PASSED} checks passed")


if __name__ == "__main__":
    main()
