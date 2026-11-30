#!/usr/bin/env python3
"""Writes scripts/parity/cases/70-traffic.json: the traffic capture and its read API (slice 9).
Runs in local (no legacy public access, emails kept) and in the server profile (legacy public
access, emails masked; local+server), so both visibility models are compared."""

import json
import os

cases = []
S1 = "parity-session-0001"
S2 = "parity-session-0002"
PROFILES = ["local", "local+server"]


def case(name, method, path, body=None, auth=None, session=None, headers=None, **extra):
    entry = {"name": f"traffic-{name}", "method": method, "path": path, "profiles": PROFILES}
    sent = dict(headers or {})
    if session:
        sent["X-Client-Session-Id"] = session
    if body is not None:
        sent.setdefault("Content-Type", "application/json")
        entry["body"] = body if isinstance(body, str) else json.dumps(body)
    if sent:
        entry["headers"] = sent
    if auth:
        entry["auth"] = auth
    entry.update(extra)
    cases.append(entry)


# Two users, each signing in inside a traffic session (the sign-in itself is anonymous).
case("signin-admin", "POST", "/api/v1/users/signin", {"username": "admin", "password": "LocalDemoAdmin123!"},
     save={"tadm": "token"})
for n, session in ((1, S1), (2, S2)):
    case(f"signup-{n}", "POST", "/api/v1/users/signup",
         {"username": f"trafficuser{n}", "email": f"trafficuser{n}@example.com", "password": f"Traffic-pass-{n}",
          "firstName": "Traf", "lastName": "Fick"})
    case(f"signin-{n}", "POST", "/api/v1/users/signin",
         {"username": f"trafficuser{n}", "password": f"Traffic-pass-{n}"}, session=session, save={f"t{n}": "token"})

# Recorded requests of user 1: reads, a body, an error, a gift card path, a query with secrets.
case("me", "GET", "/api/v1/users/me", auth="t1", session=S1)
case("products", "GET", "/api/v1/products?page=0&size=1", auth="t1", session=S1)
case("cart-add-bad", "POST", "/api/v1/cart/items", {"productId": None, "quantity": 0}, auth="t1", session=S1)
case("gift-card-lookup", "GET", "/api/v1/gift-cards/GC-ABCD-EFGH-JKLM", auth="t1", session=S1)
case("query-secret", "GET", "/api/v1/products?token=abc&email=me@example.com", auth="t1", session=S1)
case("password-change-shape", "PUT", "/api/v1/users/trafficuser1",
     {"email": "trafficuser1@example.com", "firstName": "Traf", "lastName": "Fick", "password": "x"},
     auth="t1", session=S1)
case("cookie-session", "GET", "/api/v1/users/me", auth="t2", headers={"Cookie": f"clientSessionId={S2}"})
case("not-captured-401", "GET", "/api/v1/users/me", session=S1)
case("not-captured-404", "GET", "/api/v1/nothing-here", auth="t1", session=S1)
case("not-captured-internal", "GET", "/internal/v1/jwks.json", session=S1)

# The read API.
case("info", "GET", "/api/v1/traffic/info", auth="t1", session=S1)
case("info-no-session", "GET", "/api/v1/traffic/info", auth="t1")
case("info-bad-session", "GET", "/api/v1/traffic/info", auth="t1", session="short")
case("info-anonymous", "GET", "/api/v1/traffic/info")
case("logs", "GET", "/api/v1/traffic/logs?size=50", auth="t1", session=S1, save={"cid": "content.0.correlationId"},
     wait=1)
case("logs-no-session", "GET", "/api/v1/traffic/logs?size=50", auth="t1")
case("logs-method", "GET", "/api/v1/traffic/logs?method=post&size=50", auth="t1", session=S1)
case("logs-status", "GET", "/api/v1/traffic/logs?status=400", auth="t1", session=S1)
case("logs-status-bad", "GET", "/api/v1/traffic/logs?status=abc", auth="t1", session=S1)
case("logs-path", "GET", "/api/v1/traffic/logs?pathContains=GIFT", auth="t1", session=S1)
case("logs-text", "GET", "/api/v1/traffic/logs?text=trafficuser1", auth="t1", session=S1)
case("logs-from-bad", "GET", "/api/v1/traffic/logs?from=yesterday", auth="t1", session=S1)
case("logs-window", "GET", "/api/v1/traffic/logs?from=2000-01-01T00:00:00Z&to=2000-01-02T00:00:00%2B01:00",
     auth="t1", session=S1)
case("logs-page-negative", "GET", "/api/v1/traffic/logs?page=-1", auth="t1", session=S1)
case("logs-size-clamped", "GET", "/api/v1/traffic/logs?size=0&page=1", auth="t1", session=S1)
case("logs-other-user", "GET", "/api/v1/traffic/logs?size=50", auth="t2", session=S1)
case("logs-own-session-2", "GET", "/api/v1/traffic/logs?size=50", auth="t2", session=S2)
case("logs-anonymous", "GET", "/api/v1/traffic/logs?size=50")
case("logs-anonymous-session", "GET", "/api/v1/traffic/logs?size=50", session=S1)
case("entry", "GET", "/api/v1/traffic/logs/{{cid}}", auth="t1", session=S1)
case("entry-no-session", "GET", "/api/v1/traffic/logs/{{cid}}", auth="t1")
case("entry-other-user", "GET", "/api/v1/traffic/logs/{{cid}}", auth="t2", session=S2)
case("entry-anonymous", "GET", "/api/v1/traffic/logs/{{cid}}", session=S1)
case("entry-missing", "GET", "/api/v1/traffic/logs/nope", auth="t1", session=S1)
case("ws-info", "GET", "/api/v1/ws-traffic/info")

MASKED = ("regexp_replace(regexp_replace(%s, '[0-9a-f]{8}-[0-9a-f-]{27}', '<uuid>', 'g'), "
          "'(?i)(inbox(es)?(://|/))[A-Za-z0-9_-]{32}', '\\1<token>', 'g')")
cases.append({"name": "traffic-rows", "profiles": PROFILES, "db":
              # Random ids in paths and bodies (delivery uuids, 32-character inbox tokens) are masked.
              "SELECT client_session_id, owner_username, method, " + MASKED % "path" + ", query_string, status, "
              "request_content_type, response_content_type, request_body_truncated, request_body_original_length, "
              "request_body_stored_length, " + MASKED % "request_body" + " "
              "FROM traffic_log WHERE path NOT LIKE '/api/v1/traffic/%' ORDER BY id"})
cases.append({"name": "traffic-owners", "profiles": PROFILES, "db":
              "SELECT client_session_id, username FROM traffic_session_owner ORDER BY 1"})

target = os.path.join(os.path.dirname(__file__), "..", "cases", "70-traffic.json")
with open(target, "w") as out:
    json.dump(cases, out, indent=1, ensure_ascii=False)
    out.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(target)}")
