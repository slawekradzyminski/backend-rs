#!/usr/bin/env python3
"""Writes scripts/parity/cases/60-webhooks.json: subscriptions, inboxes, the SSRF guard, test
pings, order event deliveries, the delivery log, redelivery, the admin list and the
notification-service export (slice 8). Deliveries go only to built-in inboxes, so nothing
leaves the machine; refused URLs are refused before any connection."""

import json
import os

JSON = {"Content-Type": "application/json"}
cases = []


def case(name, method, path, body=None, auth=None, headers=None, **extra):
    entry = {"name": f"wh-{name}", "method": method, "path": path, "profiles": ["local"]}
    sent = dict(headers or {})
    if body is not None:
        sent.setdefault("Content-Type", "application/json")
        entry["body"] = body if isinstance(body, str) else json.dumps(body)
    if sent:
        entry["headers"] = sent
    if auth:
        entry["auth"] = auth
    entry.update(extra)
    cases.append(entry)


def db(name, query):
    cases.append({"name": f"wh-{name}", "db": query, "profiles": ["local"]})


case("signin-admin", "POST", "/api/v1/users/signin",
     {"username": "admin", "password": "LocalDemoAdmin123!"}, save={"wadm": "token"})
for n in (1, 2):
    case(f"signup-{n}", "POST", "/api/v1/users/signup",
         {"username": f"hookuser{n}", "email": f"hookuser{n}@example.com", "password": f"Hook-pass-{n}",
          "firstName": "Hook", "lastName": "Owner"})
    case(f"signin-{n}", "POST", "/api/v1/users/signin",
         {"username": f"hookuser{n}", "password": f"Hook-pass-{n}"}, save={f"w{n}": "token"})

case("event-types", "GET", "/api/v1/webhooks/event-types", auth="w1")
case("event-types-anonymous", "GET", "/api/v1/webhooks/event-types")
case("list-empty", "GET", "/api/v1/webhooks", auth="w1")

# Inboxes.
case("inbox-list-empty", "GET", "/api/v1/webhook-inboxes", auth="w1")
case("inbox", "POST", "/api/v1/webhook-inboxes", auth="w1", save={"inbox1": "token"})
case("inbox-2", "POST", "/api/v1/webhook-inboxes", auth="w2", save={"inbox2": "token"})
case("inbox-list", "GET", "/api/v1/webhook-inboxes", auth="w1")
case("inbox-requests-empty", "GET", "/api/v1/webhook-inboxes/{{inbox1}}/requests", auth="w1")
case("inbox-requests-other", "GET", "/api/v1/webhook-inboxes/{{inbox1}}/requests", auth="w2")
case("inbox-requests-unknown", "GET", "/api/v1/webhook-inboxes/nope/requests", auth="w1")
case("inbox-extra-1", "POST", "/api/v1/webhook-inboxes", auth="w1", save={"inbox1b": "token"})
case("inbox-extra-2", "POST", "/api/v1/webhook-inboxes", auth="w1", save={"inbox1c": "token"})
case("inbox-limit", "POST", "/api/v1/webhook-inboxes", auth="w1")
case("inbox-delete-other", "DELETE", "/api/v1/webhook-inboxes/{{inbox1c}}", auth="w2")
case("inbox-delete", "DELETE", "/api/v1/webhook-inboxes/{{inbox1c}}", auth="w1")

# Subscription validation and the SSRF guard.
case("create-no-body", "POST", "/api/v1/webhooks", auth="w1", headers=JSON)
case("create-empty", "POST", "/api/v1/webhooks", {}, auth="w1")
case("create-blank", "POST", "/api/v1/webhooks", {"url": " ", "events": [], "description": "d" * 256}, auth="w1")
case("create-events-not-array", "POST", "/api/v1/webhooks", {"url": "inbox://x", "events": "order.paid"}, auth="w1")
case("create-event-not-string", "POST", "/api/v1/webhooks", {"url": "inbox://x", "events": [1]}, auth="w1")
case("create-too-many-events", "POST", "/api/v1/webhooks",
     {"url": "inbox://x", "events": ["order.paid"] * 21}, auth="w1")
case("create-unknown-event", "POST", "/api/v1/webhooks",
     {"url": "inbox://x", "events": ["order.paid", "card-refund.requested"]}, auth="w1")
case("create-null-event", "POST", "/api/v1/webhooks", {"url": "inbox://x", "events": [None]}, auth="w1")
for name, url in [("unknown-inbox", "inbox://nope"), ("other-inbox", "inbox://{{inbox2}}"),
                  ("ftp", "ftp://example.com/x"), ("relative", "example.com/hook"),
                  ("credentials", "https://user:pw@example.com/x"), ("localhost", "https://localhost/x"),
                  ("local-suffix", "https://printer.local/x"), ("internal", "https://db.internal/x"),
                  ("single-label", "https://intranet/x"), ("private-ip", "https://10.1.2.3/x"),
                  ("loopback-ip", "https://127.0.0.1/x"), ("metadata", "http://169.254.169.254/latest"),
                  ("ipv6-loopback", "https://[::1]/x"), ("mapped", "https://[::ffff:10.0.0.1]/x"),
                  ("port", "https://1.1.1.1:8443/x"), ("long", "https://example.com/" + "a" * 2040)]:
    case(f"create-{name}", "POST", "/api/v1/webhooks", {"url": url, "events": ["order.created"]}, auth="w1")

# Subscriptions on the inbox.
case("create", "POST", "/api/v1/webhooks",
     {"url": " INBOX://{{inbox1}} ", "events": [" order.created", "order.cancelled", "order.created",
                                                 "webhook.ping"],
      "description": "Inbox hook"}, auth="w1", save={"sub1": "id"})
case("create-public", "POST", "/api/v1/webhooks",
     {"url": "https://1.1.1.1/hooks", "events": ["order.paid"]}, auth="w2", save={"sub2": "id"})
case("list", "GET", "/api/v1/webhooks", auth="w1")
case("get", "GET", "/api/v1/webhooks/{{sub1}}", auth="w1")
case("get-other", "GET", "/api/v1/webhooks/{{sub1}}", auth="w2")
case("get-missing", "GET", "/api/v1/webhooks/999999", auth="w1")
case("get-bad-id", "GET", "/api/v1/webhooks/abc", auth="w1")
case("update", "PUT", "/api/v1/webhooks/{{sub1}}",
     {"url": "inbox://{{inbox1}}", "events": ["order.created", "webhook.ping", "order.cancelled"],
      "description": None}, auth="w1")
case("update-other", "PUT", "/api/v1/webhooks/{{sub1}}",
     {"url": "inbox://{{inbox1}}", "events": ["order.created"]}, auth="w2")
case("update-invalid", "PUT", "/api/v1/webhooks/{{sub1}}", {"url": "", "events": []}, auth="w1")
case("rotate", "POST", "/api/v1/webhooks/{{sub1}}/rotate-secret", auth="w1")
case("rotate-other", "POST", "/api/v1/webhooks/{{sub1}}/rotate-secret", auth="w2")

# A test ping lands in the inbox.
case("test", "POST", "/api/v1/webhooks/{{sub1}}/test", auth="w1", save={"ping": "id"})
case("test-other", "POST", "/api/v1/webhooks/{{sub1}}/test", auth="w2")
case("inbox-requests", "GET", "/api/v1/webhook-inboxes/{{inbox1}}/requests", auth="w1")
case("deliveries", "GET", "/api/v1/webhooks/{{sub1}}/deliveries", auth="w1")
case("delivery", "GET", "/api/v1/webhooks/{{sub1}}/deliveries/{{ping}}", auth="w1")
case("delivery-bad-uuid", "GET", "/api/v1/webhooks/{{sub1}}/deliveries/nope", auth="w1")
case("delivery-missing", "GET", "/api/v1/webhooks/{{sub1}}/deliveries/33333333-3333-4333-8333-333333333333",
     auth="w1")
case("redeliver", "POST", "/api/v1/webhooks/{{sub1}}/deliveries/{{ping}}/redeliver", auth="w1")
case("redeliver-missing", "POST",
     "/api/v1/webhooks/{{sub1}}/deliveries/33333333-3333-4333-8333-333333333333/redeliver", auth="w1")

# An order event delivered after commit.
case("product", "POST", "/api/v1/products",
     {"name": "Hook Lamp", "description": "A lamp", "price": 12.5, "stockQuantity": 5,
      "category": "Home", "imageUrl": "https://example.com/l.png"}, auth="wadm", save={"wp": "id"})
case("add", "POST", "/api/v1/cart/items", '{"productId": {{wp}}, "quantity": 1}', auth="w1", wait=1)
case("checkout", "POST", "/api/v1/orders",
     {"street": "Main 1", "city": "Warsaw", "state": "M", "zipCode": "00-001", "country": "Poland"},
     auth="w1", save={"worder": "id"})
case("cancel", "POST", "/api/v1/orders/{{worder}}/cancel", auth="w1")
case("deliveries-after-order", "GET", "/api/v1/webhooks/{{sub1}}/deliveries?size=50", auth="w1", wait=2)
case("deliveries-delivered", "GET", "/api/v1/webhooks/{{sub1}}/deliveries?status=DELIVERED&size=2&page=1",
     auth="w1")
case("deliveries-bad-status", "GET", "/api/v1/webhooks/{{sub1}}/deliveries?status=LOST", auth="w1")
case("deliveries-other", "GET", "/api/v1/webhooks/{{sub1}}/deliveries", auth="w2")
case("inbox-after-order", "GET", "/api/v1/webhook-inboxes/{{inbox1}}/requests", auth="w1")

# Disabled subscriptions refuse tests; re-enabling resets.
case("disable", "PUT", "/api/v1/webhooks/{{sub1}}",
     {"url": "inbox://{{inbox1}}", "events": ["webhook.ping"], "active": False}, auth="w1")
case("test-disabled", "POST", "/api/v1/webhooks/{{sub1}}/test", auth="w1")
case("redeliver-disabled", "POST", "/api/v1/webhooks/{{sub1}}/deliveries/{{ping}}/redeliver", auth="w1")
case("enable", "PUT", "/api/v1/webhooks/{{sub1}}",
     {"url": "inbox://{{inbox1}}", "events": ["webhook.ping", "order.created"], "active": True}, auth="w1")

# A deleted inbox: the delivery is refused for good.
case("inbox-1b-hook", "POST", "/api/v1/webhooks",
     {"url": "inbox://{{inbox1b}}", "events": ["webhook.ping"]}, auth="w1", save={"sub3": "id"})
case("inbox-1b-delete", "DELETE", "/api/v1/webhook-inboxes/{{inbox1b}}", auth="w1")
case("test-gone-inbox", "POST", "/api/v1/webhooks/{{sub3}}/test", auth="w1")

# Subscription limit (5 per user).
for n in range(3):
    case(f"fill-{n}", "POST", "/api/v1/webhooks", {"url": "inbox://{{inbox1}}", "events": ["order.paid"]}, auth="w1")
case("limit", "POST", "/api/v1/webhooks", {"url": "inbox://{{inbox1}}", "events": ["order.paid"]}, auth="w1")

# Admin list and the export.
case("admin-list", "GET", "/api/v1/admin/webhooks?size=500", auth="wadm")
case("admin-list-user", "GET", "/api/v1/admin/webhooks?username=%20hookuser2%20", auth="wadm")
case("admin-list-forbidden", "GET", "/api/v1/admin/webhooks", auth="w1")
case("export", "GET", "/internal/v1/webhooks/export", headers={"X-Service-Token": "local-notification-token"})
case("export-wrong-caller", "GET", "/internal/v1/webhooks/export",
     headers={"X-Service-Token": "local-warehouse-token"})

case("delete-other", "DELETE", "/api/v1/webhooks/{{sub1}}", auth="w2")
case("delete", "DELETE", "/api/v1/webhooks/{{sub3}}", auth="w1")
case("delete-again", "DELETE", "/api/v1/webhooks/{{sub3}}", auth="w1")

db("deliveries-table", "SELECT s.username, d.event_type, d.status, d.attempts, d.last_status_code, d.last_error, "
   "d.response_snippet, d.next_attempt_at IS NULL, d.delivered_at IS NULL, d.request_id IS NOT NULL, "
   "d.traceparent IS NOT NULL FROM webhook_deliveries d JOIN webhook_subscriptions s ON s.id = d.subscription_id "
   "ORDER BY s.id, d.event_type, d.status, d.attempts")
db("subscriptions-table", "SELECT id, username, regexp_replace(url, '//.*', '//<token>'), description, events, active, consecutive_failures, "
   "disabled_reason, left(secret, 3) <> 'whs', created_at <= updated_at FROM webhook_subscriptions ORDER BY id")
db("inbox-requests-table", "SELECT count(*), sum(length(body)) > 0 FROM webhook_inbox_requests")

target = os.path.join(os.path.dirname(__file__), "..", "cases", "60-webhooks.json")
with open(target, "w") as out:
    json.dump(cases, out, indent=1, ensure_ascii=False)
    out.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(target)}")
