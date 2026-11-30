#!/usr/bin/env python3
"""Writes scripts/parity/cases/20-mfa-reset-email.json (slice 3): MFA, password reset, email
events, the email endpoint and the local outbox. Edit this file, not the JSON."""

import json
import os

JSON = {"Content-Type": "application/json"}
cases = []


TIES = {"mfa-recovery-empty-object", "mfa-recovery-blank-both", "mfa-disable-empty", "mfa-2fa-empty-object",
        "mfa-2fa-blank", "mfa-2fa-null"}


def case(name, method, path, body=None, auth=None, headers=None, **extra):
    if name in TIES:
        extra["unordered_keys"] = True
    item = {"name": name, "method": method, "path": path, "headers": dict(JSON if body is not None else {}, **(headers or {}))}
    if body is not None:
        item["body"] = body if isinstance(body, str) else json.dumps(body)
    if auth:
        item["auth"] = auth
    item.update(extra)
    cases.append(item)


def db(name, query, **extra):
    cases.append({"name": name, "db": query, **extra})


def user(n):
    return f"mfauser{n:02d}", f"Passw0rd-mfa-{n}", f"mfauser{n:02d}@example.com"


# Accounts of this file (the users cases log out and delete the seeded ones).
for n in range(1, 8):
    name, password, email = user(n)
    case(f"mfa-signup-{n}", "POST", "/api/v1/users/signup",
         {"username": name, "email": email, "password": password, "firstName": "Multi", "lastName": "Factor"})
    case(f"mfa-signin-{n}", "POST", "/api/v1/users/signin", {"username": name, "password": password},
         save={f"m{n}": "token", f"m{n}_refresh": "refreshToken"})
case("mfa-signin-admin", "POST", "/api/v1/users/signin", {"username": "admin", "password": "LocalDemoAdmin123!"},
     save={"madmin": "token"})

M1 = user(1)
CRED = ("SELECT c.enabled, c.last_accepted_time_step IS NULL, c.confirmed_at IS NULL, c.version, "
        "left(c.secret_ciphertext, 3), length(c.secret_ciphertext), c.setup_expires_at - c.created_at "
        "FROM mfa_credential c JOIN app_user u ON u.id = c.user_id WHERE u.username = '{u}'")
CODES = ("SELECT count(*), count(used_at), min(length(selector)), max(length(selector)), "
         "min(left(verifier_hash, 7)), min(length(verifier_hash)), max(r.version) FROM mfa_recovery_code r "
         "JOIN mfa_credential c ON c.id = r.credential_id JOIN app_user u ON u.id = c.user_id WHERE u.username = '{u}'")
CHALLENGE = ("SELECT length(h.token_hash), h.consumed_at IS NULL, h.failed_attempts, h.version, "
             "h.expires_at - h.created_at FROM mfa_challenge h JOIN app_user u ON u.id = h.user_id "
             "WHERE u.username = '{u}' ORDER BY h.id")
REFRESH = ("SELECT count(*) FROM refresh_token t JOIN app_user u ON u.id = t.user_id WHERE u.username = '{u}'")

# --- status and setup ------------------------------------------------------------------------
case("mfa-status-anonymous", "GET", "/api/v1/users/2fa/status")
case("mfa-status-garbage-token", "GET", "/api/v1/users/2fa/status", headers={"Authorization": "Bearer nope"})
case("mfa-status-disabled", "GET", "/api/v1/users/2fa/status", auth="m1")
case("mfa-status-text-html", "GET", "/api/v1/users/2fa/status", auth="m1", headers={"Accept": "text/html"})
case("mfa-status-problem-json", "GET", "/api/v1/users/2fa/status", auth="m1", headers={"Accept": "application/problem+json"})
case("mfa-status-post", "POST", "/api/v1/users/2fa/status", auth="m1")
case("mfa-setup-anonymous", "POST", "/api/v1/users/2fa/setup")
case("mfa-setup-get", "GET", "/api/v1/users/2fa/setup", auth="m1")
case("mfa-setup-patch", "PATCH", "/api/v1/users/2fa/setup", auth="m1")
case("mfa-setup-options", "OPTIONS", "/api/v1/users/2fa/setup", auth="m1")
case("mfa-setup-first", "POST", "/api/v1/users/2fa/setup", auth="m1", save={"s1": "secret"})
db("mfa-setup-first-row", CRED.format(u=M1[0]))
case("mfa-setup-again", "POST", "/api/v1/users/2fa/setup", auth="m1", save={"s1": "secret"})
db("mfa-setup-again-row", CRED.format(u=M1[0]))
# A setup answered 406 still replaced the secret (the transaction committed first).
case("mfa-setup-text-html", "POST", "/api/v1/users/2fa/setup", auth="m1", headers={"Accept": "text/html"})
db("mfa-setup-text-html-row", CRED.format(u=M1[0]))
case("mfa-setup-with-body", "POST", "/api/v1/users/2fa/setup", "{bad", auth="m1", save={"s1": "secret"})

# --- confirm ---------------------------------------------------------------------------------
for label, body in [("empty-object", "{}"), ("null", '{"code":null}'), ("blank", '{"code":""}'),
                    ("spaces", '{"code":"   "}'), ("five-digits", '{"code":"12345"}'),
                    ("seven-digits", '{"code":"1234567"}'), ("letters", '{"code":"abcdef"}'),
                    ("number", '{"code":123456}'), ("arabic-digits", '{"code":"\\u0661\\u0662\\u0663\\u0664\\u0665\\u0666"}'),
                    ("array", "[]"), ("malformed", "{bad"), ("empty", "")]:
    case(f"mfa-confirm-{label}", "POST", "/api/v1/users/2fa/confirm", body, auth="m1")
case("mfa-confirm-no-content-type", "POST", "/api/v1/users/2fa/confirm", auth="m1", body='{"code":"123456"}', headers={"Content-Type": "text/plain"})
case("mfa-confirm-anonymous", "POST", "/api/v1/users/2fa/confirm", {"code": "123456"})
case("mfa-confirm-wrong-code", "POST", "/api/v1/users/2fa/confirm", {"code": "000000"}, auth="m1")
case("mfa-confirm-before-setup", "POST", "/api/v1/users/2fa/confirm", {"code": "123456"}, auth="m2")
case("mfa-confirm-ok", "POST", "/api/v1/users/2fa/confirm", '{"code":"{{c}}"}', auth="m1",
     totp={"c": {"secret": "s1"}}, save={"r1a": "recoveryCodes.0", "r1b": "recoveryCodes.1"})
db("mfa-confirm-ok-row", CRED.format(u=M1[0]))
db("mfa-confirm-ok-codes", CODES.format(u=M1[0]))
db("mfa-confirm-ok-refresh-tokens", REFRESH.format(u=M1[0]))
case("mfa-confirm-revoked-refresh", "POST", "/api/v1/users/refresh", '{"refreshToken":"{{m1_refresh}}"}')
case("mfa-confirm-again", "POST", "/api/v1/users/2fa/confirm", {"code": "123456"}, auth="m1")
case("mfa-setup-when-enabled", "POST", "/api/v1/users/2fa/setup", auth="m1")
case("mfa-status-enabled", "GET", "/api/v1/users/2fa/status", auth="m1")

# --- recovery codes ----------------------------------------------------------------------------
P1 = M1[1]
for label, body in [("empty-object", {}), ("password-only", {"password": P1}), ("code-only", {"code": "123456"}),
                    ("short-code", {"password": P1, "code": "12345"}), ("long-code", {"password": P1, "code": "1" * 33}),
                    ("long-password", {"password": "p" * 256, "code": "123456"}),
                    ("blank-both", {"password": " ", "code": " "}), ("number-code", '{"password":"x","code":123456}')]:
    case(f"mfa-recovery-{label}", "POST", "/api/v1/users/2fa/recovery-codes", body, auth="m1")
case("mfa-recovery-wrong-password", "POST", "/api/v1/users/2fa/recovery-codes", {"password": "wrong-password", "code": "123456"}, auth="m1")
case("mfa-recovery-not-enabled", "POST", "/api/v1/users/2fa/recovery-codes", {"password": user(2)[1], "code": "123456"}, auth="m2")
case("mfa-recovery-not-enabled-wrong-password", "POST", "/api/v1/users/2fa/recovery-codes", {"password": "wrong-password", "code": "123456"}, auth="m2")
case("mfa-recovery-replayed-totp", "POST", "/api/v1/users/2fa/recovery-codes", '{"password":"%s","code":"{{c}}"}' % P1,
     auth="m1", totp={"c": {"secret": "s1", "step": "last"}})
case("mfa-recovery-with-recovery-code", "POST", "/api/v1/users/2fa/recovery-codes", '{"password":"%s","code":"{{r1a}}"}' % P1, auth="m1")
case("mfa-recovery-ok", "POST", "/api/v1/users/2fa/recovery-codes", '{"password":"%s","code":"{{c}}"}' % P1,
     auth="m1", totp={"c": {"secret": "s1"}}, save={"r2a": "recoveryCodes.0", "r2b": "recoveryCodes.1", "r2c": "recoveryCodes.2"})
db("mfa-recovery-ok-row", CRED.format(u=M1[0]))
db("mfa-recovery-ok-codes", CODES.format(u=M1[0]))
case("mfa-recovery-status", "GET", "/api/v1/users/2fa/status", auth="m1")

# --- sign-in challenge -----------------------------------------------------------------------
case("mfa-signin-challenge", "POST", "/api/v1/users/signin", {"username": M1[0], "password": P1}, save={"ch1": "challengeToken"})
db("mfa-signin-challenge-row", CHALLENGE.format(u=M1[0]))
for label, body in [("empty-object", {}), ("short-code", {"challengeToken": "x", "code": "12345"}),
                    ("long-token", {"challengeToken": "t" * 256, "code": "123456"}),
                    ("long-code", {"challengeToken": "x", "code": "1" * 33}),
                    ("number-token", '{"challengeToken":1,"code":"123456"}'), ("null", "null"),
                    ("blank", {"challengeToken": "  ", "code": "      "})]:
    case(f"mfa-2fa-{label}", "POST", "/api/v1/users/signin/2fa", body)
case("mfa-2fa-unknown-challenge", "POST", "/api/v1/users/signin/2fa", {"challengeToken": "unknown-challenge", "code": "123456"})
case("mfa-2fa-get", "GET", "/api/v1/users/signin/2fa")
case("mfa-2fa-replaced-recovery-code", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch1}}","code":"{{r1a}}"}')
db("mfa-2fa-replaced-recovery-code-row", CHALLENGE.format(u=M1[0]))
case("mfa-2fa-recovery-code", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch1}}","code":"{{r2a}}"}', save={"m1": "token"})
db("mfa-2fa-recovery-code-row", CHALLENGE.format(u=M1[0]))
db("mfa-2fa-recovery-code-codes", CODES.format(u=M1[0]))
case("mfa-2fa-recovery-code-status", "GET", "/api/v1/users/2fa/status", auth="m1")
case("mfa-2fa-replayed-challenge", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch1}}","code":"{{r2b}}"}')
case("mfa-signin-challenge-2", "POST", "/api/v1/users/signin", {"username": M1[0], "password": P1}, save={"ch2": "challengeToken"})
case("mfa-2fa-used-recovery-code", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch2}}","code":"{{r2a}}"}')
case("mfa-2fa-replayed-totp", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch2}}","code":"{{c}}"}', totp={"c": {"secret": "s1", "step": "last"}})
case("mfa-2fa-totp", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch2}}","code":"{{c}}"}', totp={"c": {"secret": "s1"}})
db("mfa-2fa-totp-row", CHALLENGE.format(u=M1[0]))
db("mfa-2fa-totp-credential", CRED.format(u=M1[0]))
case("mfa-signin-challenge-3", "POST", "/api/v1/users/signin", {"username": M1[0], "password": P1}, save={"ch3": "challengeToken"})
case("mfa-signin-challenge-4", "POST", "/api/v1/users/signin", {"username": M1[0], "password": P1}, save={"ch4": "challengeToken"})
db("mfa-signin-challenge-4-rows", CHALLENGE.format(u=M1[0]))
case("mfa-2fa-superseded-challenge", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch3}}","code":"{{r2b}}"}')
case("mfa-2fa-lower-case-recovery-code", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch4}}","code":" {{r2b}} "}')
case("mfa-signin-challenge-wrong-password", "POST", "/api/v1/users/signin", {"username": M1[0], "password": "wrong-password"})

# Attempts: the fifth wrong code consumes the challenge, committed before the 401.
M3 = user(3)
case("mfa-m3-setup", "POST", "/api/v1/users/2fa/setup", auth="m3", save={"s3": "secret"})
case("mfa-m3-confirm", "POST", "/api/v1/users/2fa/confirm", '{"code":"{{c}}"}', auth="m3", totp={"c": {"secret": "s3"}})
case("mfa-m3-challenge", "POST", "/api/v1/users/signin", {"username": M3[0], "password": M3[1]}, save={"ch5": "challengeToken"})
case("mfa-m3-wrong-1", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch5}}","code":"WRONG-WRONG-WRONG-WRONG"}')
db("mfa-m3-wrong-1-row", CHALLENGE.format(u=M3[0]))
case("mfa-m3-wrong-totp", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch5}}","code":"000000"}')
case("mfa-m3-wrong-5", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch5}}","code":"not-a-code"}', repeat=3)
db("mfa-m3-wrong-5-row", CHALLENGE.format(u=M3[0]))
case("mfa-m3-after-limit", "POST", "/api/v1/users/signin/2fa", '{"challengeToken":"{{ch5}}","code":"{{c}}"}', totp={"c": {"secret": "s3", "step": "previous"}})
db("mfa-m3-after-limit-credential", CRED.format(u=M3[0]))

# --- disable ---------------------------------------------------------------------------------
case("mfa-disable-not-enabled", "POST", "/api/v1/users/2fa/disable", {"password": user(2)[1], "code": "123456"}, auth="m2")
case("mfa-disable-empty", "POST", "/api/v1/users/2fa/disable", {}, auth="m1")
case("mfa-disable-wrong-password", "POST", "/api/v1/users/2fa/disable", {"password": "wrong-password", "code": "123456"}, auth="m1")
case("mfa-disable-invalid-recovery-code", "POST", "/api/v1/users/2fa/disable", {"password": P1, "code": "AAAA-BBBB-CCCC-DDDD-EEEE"}, auth="m1")
case("mfa-disable-anonymous", "POST", "/api/v1/users/2fa/disable", {"password": P1, "code": "123456"})
case("mfa-disable-ok", "POST", "/api/v1/users/2fa/disable", '{"password":"%s","code":"{{r2c}}"}' % P1, auth="m1")
db("mfa-disable-ok-rows", "SELECT (SELECT count(*) FROM mfa_credential c JOIN app_user u ON u.id = c.user_id WHERE u.username = '%s'), "
   "(SELECT count(*) FROM mfa_challenge h JOIN app_user u ON u.id = h.user_id WHERE u.username = '%s')" % (M1[0], M1[0]))
db("mfa-disable-ok-refresh-tokens", REFRESH.format(u=M1[0]))
case("mfa-disable-status", "GET", "/api/v1/users/2fa/status", auth="m1")
case("mfa-disable-again", "POST", "/api/v1/users/2fa/disable", {"password": P1, "code": "123456"}, auth="m1")
case("mfa-disable-signin", "POST", "/api/v1/users/signin", {"username": M1[0], "password": P1})
# Disable with a TOTP code.
case("mfa-m3-disable-totp", "POST", "/api/v1/users/2fa/disable", '{"password":"%s","code":"{{c}}"}' % M3[1], auth="m3", totp={"c": {"secret": "s3"}})
db("mfa-m3-disable-totp-rows", CRED.format(u=M3[0]))

# --- setup expiry ----------------------------------------------------------------------------
M4 = user(4)
case("mfa-m4-setup", "POST", "/api/v1/users/2fa/setup", auth="m4", save={"s4": "secret"})
case("mfa-m4-confirm-expired", "POST", "/api/v1/users/2fa/confirm", {"code": "123456"}, auth="m4",
     sql=["UPDATE mfa_credential SET setup_expires_at = now() - interval '1 minute' WHERE user_id = (SELECT id FROM app_user WHERE username = '%s')" % M4[0]])
case("mfa-m4-setup-after-expiry", "POST", "/api/v1/users/2fa/setup", auth="m4", save={"s4": "secret"})
db("mfa-m4-setup-after-expiry-row", CRED.format(u=M4[0]))
# A user deleted while signed in: the stale-JWT 500 (the filter), as everywhere.
M7 = user(7)
case("mfa-m7-forget", "DELETE", f"/api/v1/users/{M7[0]}/right-to-be-forgotten", auth="m7")
case("mfa-m7-status-deleted", "GET", "/api/v1/users/2fa/status", auth="m7")

# --- password forgot -------------------------------------------------------------------------
M5 = user(5)
for label, body in [("empty-object", {}), ("null-identifier", {"identifier": None}), ("blank", {"identifier": "  "}),
                    ("number", '{"identifier":5}'), ("malformed", "{bad"), ("empty", "")]:
    case(f"reset-forgot-{label}", "POST", "/api/v1/users/password/forgot", body)
case("reset-forgot-unknown", "POST", "/api/v1/users/password/forgot", {"identifier": "missing-user-for-reset"})
case("reset-forgot-unknown-email", "POST", "/api/v1/users/password/forgot", {"identifier": "nobody@example.com"})
case("reset-forgot-get", "GET", "/api/v1/users/password/forgot")
case("reset-forgot-text-html", "POST", "/api/v1/users/password/forgot", {"identifier": "missing-user-for-reset"}, headers={"Accept": "text/html"})
case("reset-forgot-user", "POST", "/api/v1/users/password/forgot", {"identifier": M5[0]},
     headers={"X-Request-Id": "parity-forgot-1", "User-Agent": "parity-agent/1.0"})
# request_ip is the peer address (172.x for a container behind a published port, 127.0.0.1 for
# the binary on the host), so only its presence is compared.
TOKEN = ("SELECT length(t.token_hash), t.consumed_at IS NULL, t.request_ip IS NOT NULL, t.user_agent, t.version, "
         "CASE WHEN t.expires_at < now() THEN 'expired' ELSE (t.expires_at - t.requested_at)::text END FROM password_reset_token t JOIN app_user u ON u.id = t.user_id "
         "WHERE u.username = '{u}' ORDER BY t.id")
EVENTS_EXACT = ("SELECT e.type, e.status, e.recipient_email, e.destination, e.attempts, e.next_attempt_at IS NULL, "
          "e.failure_reason, e.request_id, "
          "CASE WHEN e.correlation_request_id ~ '^[0-9a-f-]{{36}}$' THEN '<generated>' ELSE e.correlation_request_id END, e.traceparent ~ '^00-[0-9a-f]{{32}}-[0-9a-f]{{16}}-01$', "
          "regexp_replace(e.payload::jsonb::text, 'token=[A-Za-z0-9_-]{{43}}', 'token=<token>', 'g'), e.created_at = e.updated_at "
          "FROM email_event e JOIN app_user u ON u.id = e.user_id WHERE u.username = '{u}' ORDER BY e.id")
# Outside the retry variant the random training delay decides when an event is sent or fails,
# so the delivery columns are left out.
EVENTS = EVENTS_EXACT.replace("e.status, ", "").replace("e.attempts, e.next_attempt_at IS NULL, ", "") \
    .replace("e.failure_reason, ", "").replace(", e.created_at = e.updated_at", "")
db("reset-forgot-user-token", TOKEN.format(u=M5[0]))
db("reset-forgot-user-events", EVENTS.format(u=M5[0]))
case("reset-forgot-email-upper-case", "POST", "/api/v1/users/password/forgot", {"identifier": M5[2].upper()},
     headers={"X-Request-Id": "parity-forgot-2"})
db("reset-forgot-email-token", TOKEN.format(u=M5[0]))
case("reset-forgot-username-upper-case", "POST", "/api/v1/users/password/forgot", {"identifier": M5[0].upper()},
     headers={"X-Request-Id": "parity-forgot-3"})
db("reset-forgot-username-events", EVENTS.format(u=M5[0]))
case("reset-email-events", "GET", "/api/v1/users/me/email-events", mask_delivery=True, auth="m5")
case("reset-email-events-anonymous", "GET", "/api/v1/users/me/email-events")

# --- password reset --------------------------------------------------------------------------
KNOWN = "known-reset-token-for-parity-checks-0000000"
SET_KNOWN = ("UPDATE password_reset_token SET token_hash = encode(sha256('%s'::bytea), 'hex') "
             "WHERE user_id = (SELECT id FROM app_user WHERE username = '%s')")
for label, body in [("empty-object", {}), ("short", {"token": "", "newPassword": "short", "confirmPassword": ""}),
                    ("long-password", {"token": "x", "newPassword": "é" * 37, "confirmPassword": "é" * 37}),
                    ("number", '{"token":1}'), ("blank", {"token": " ", "newPassword": " ", "confirmPassword": " "})]:
    case(f"reset-reset-{label}", "POST", "/api/v1/users/password/reset", body)
case("reset-reset-mismatch-unknown-token", "POST", "/api/v1/users/password/reset",
     {"token": "nope", "newPassword": "New-password-1", "confirmPassword": "New-password-2"})
case("reset-reset-unknown-token", "POST", "/api/v1/users/password/reset",
     {"token": "nope", "newPassword": "New-password-1", "confirmPassword": "New-password-1"})
case("reset-reset-expired", "POST", "/api/v1/users/password/reset",
     {"token": KNOWN, "newPassword": "New-password-1", "confirmPassword": "New-password-1"},
     sql=[SET_KNOWN % (KNOWN, M5[0]),
          "UPDATE password_reset_token SET expires_at = now() - interval '1 minute' WHERE user_id = (SELECT id FROM app_user WHERE username = '%s')" % M5[0]])
db("reset-reset-expired-kept", TOKEN.format(u=M5[0]))
case("reset-reset-used", "POST", "/api/v1/users/password/reset",
     {"token": KNOWN, "newPassword": "New-password-1", "confirmPassword": "New-password-1"},
     sql=["UPDATE password_reset_token SET expires_at = now() + interval '5 minutes', consumed_at = now() WHERE user_id = (SELECT id FROM app_user WHERE username = '%s')" % M5[0]])
case("reset-reset-ok", "POST", "/api/v1/users/password/reset",
     {"token": KNOWN, "newPassword": "New-password-1", "confirmPassword": "New-password-1"},
     headers={"X-Request-Id": "parity-reset-1"},
     sql=["UPDATE password_reset_token SET consumed_at = NULL WHERE user_id = (SELECT id FROM app_user WHERE username = '%s')" % M5[0]])
db("reset-reset-ok-user", "SELECT token_version, left(password, 7) FROM app_user WHERE username = '%s'" % M5[0])
db("reset-reset-ok-tokens", TOKEN.format(u=M5[0]))
db("reset-reset-ok-refresh", REFRESH.format(u=M5[0]))
db("reset-reset-ok-events", EVENTS.format(u=M5[0]))
case("reset-reset-again", "POST", "/api/v1/users/password/reset",
     {"token": KNOWN, "newPassword": "New-password-1", "confirmPassword": "New-password-1"})
case("reset-old-jwt", "GET", "/api/v1/users/me", auth="m5")
case("reset-old-password", "POST", "/api/v1/users/signin", {"username": M5[0], "password": M5[1]})
case("reset-new-password", "POST", "/api/v1/users/signin", {"username": M5[0], "password": "New-password-1"}, save={"m5": "token"})
case("reset-email-events-after", "GET", "/api/v1/users/me/email-events", mask_delivery=True, auth="m5")

# --- POST /api/v1/email ----------------------------------------------------------------------
M6 = user(6)
for label, body in [("empty-object", {}), ("invalid-email", {"to": "nope", "subject": " ", "message": "m"}),
                    ("template-unknown", {"to": "a@b.cd", "subject": "s", "message": "m", "template": "BOGUS"}),
                    ("template-number", {"to": "a@b.cd", "subject": "s", "message": "m", "template": 1}),
                    ("template-zero", {"to": "a@b.cd", "subject": "s", "message": "m", "template": 0}),
                    ("template-out-of-range", {"to": "a@b.cd", "subject": "s", "message": "m", "template": 13}),
                    ("template-negative", {"to": "a@b.cd", "subject": "s", "message": "m", "template": -1}),
                    ("template-decimal", {"to": "a@b.cd", "subject": "s", "message": "m", "template": 1.5}),
                    ("template-boolean", {"to": "a@b.cd", "subject": "s", "message": "m", "template": True}),
                    ("template-empty", {"to": "a@b.cd", "subject": "s", "message": "m", "template": ""}),
                    ("template-lower-case", {"to": "a@b.cd", "subject": "s", "message": "m", "template": "generic"}),
                    ("properties-string", {"to": "a@b.cd", "subject": "s", "message": "m", "properties": "x"}),
                    ("properties-array", {"to": "a@b.cd", "subject": "s", "message": "m", "properties": []}),
                    ("properties-number-value", {"to": "a@b.cd", "subject": "s", "message": "m", "properties": {"a": 1}}),
                    ("properties-object-value", {"to": "a@b.cd", "subject": "s", "message": "m", "properties": {"a": {}}}),
                    ("to-number", '{"to":1,"subject":"s","message":"m"}'),
                    ("invalid-before-template", {"to": "nope", "subject": "s", "message": "m", "template": "ORDER_SHIPPED"}),
                    ("system-template", {"to": "a@b.cd", "subject": "s", "message": "m", "template": "PASSWORD_RESET_REQUESTED"}),
                    ("malformed", "{bad")]:
    case(f"email-{label}", "POST", "/api/v1/email", body, auth="m6")
case("email-anonymous", "POST", "/api/v1/email", {"to": "a@b.cd", "subject": "s", "message": "m"})
case("email-generic", "POST", "/api/v1/email",
     {"to": "Someone@Example.com", "subject": "Hello", "message": "Line 1\nLine 2", "template": "GENERIC",
      "properties": {"b": "2", "a": None, "c": "3", "b": "4"}},
     auth="m6", headers={"X-Request-Id": "parity-email-1"})
case("email-no-template", "POST", "/api/v1/email", '{"to":"x@y.zz","subject":"S","message":"M","properties":null,"extra":1}',
     auth="m6", headers={"X-Request-Id": "parity-email-2"})
case("email-text-html", "POST", "/api/v1/email", {"to": "x@y.zz", "subject": "S", "message": "M"},
     auth="m6", headers={"Accept": "text/html", "X-Request-Id": "parity-email-3"})
db("email-events-rows", EVENTS.format(u=M6[0]))
case("email-admin-system-template", "POST", "/api/v1/email",
     {"to": "admin-mail@example.com", "subject": "S", "message": "M", "template": "ORDER_SHIPPED", "properties": {"orderId": "7"}},
     auth="madmin", headers={"X-Request-Id": "parity-email-4"})
db("email-admin-events-rows", EVENTS.format(u="admin"))
case("email-get", "GET", "/api/v1/email", auth="m6")
case("email-events-list", "GET", "/api/v1/users/me/email-events", mask_delivery=True, auth="m6")

# --- local outbox ----------------------------------------------------------------------------
OUT = "/api/v1/local/email/outbox"
case("outbox-anonymous", "GET", OUT)
case("outbox-client", "GET", OUT, auth="m6")
case("outbox-client-delete", "DELETE", OUT, auth="m6")
case("outbox-admin-no-key", "GET", OUT, auth="madmin")
case("outbox-admin-wrong-key", "GET", OUT, auth="madmin", headers={"X-Local-Outbox-Key": "wrong"})
case("outbox-admin-prefix-key", "GET", OUT, auth="madmin", headers={"X-Local-Outbox-Key": "parity-outbox-ke"})
case("outbox-admin-key", "GET", OUT, auth="madmin", headers={"X-Local-Outbox-Key": "parity-outbox-key"})
case("outbox-admin-key-text-html", "GET", OUT, auth="madmin", headers={"X-Local-Outbox-Key": "parity-outbox-key", "Accept": "text/html"})
case("outbox-admin-delete-wrong-key", "DELETE", OUT, auth="madmin", headers={"X-Local-Outbox-Key": "wrong"})
case("outbox-admin-delete", "DELETE", OUT, auth="madmin", headers={"X-Local-Outbox-Key": "parity-outbox-key"})
case("outbox-patch", "PATCH", OUT, auth="madmin")
case("outbox-options", "OPTIONS", OUT, auth="madmin")

# --- rate limits (variant local:mfaratelimit) ------------------------------------------------
RL = ["local:mfaratelimit"]
case("rl-mfa-signin-client", "POST", "/api/v1/users/signin", {"username": "client", "password": "client"}, save={"rlc": "token"}, profiles=RL)
case("rl-mfa-user", "POST", "/api/v1/users/2fa/setup", auth="rlc", repeat=3, profiles=RL)
case("rl-mfa-user-invalid-body-not-counted", "POST", "/api/v1/users/2fa/confirm", {}, auth="rlc", profiles=RL)
case("rl-mfa-status-not-limited", "GET", "/api/v1/users/2fa/status", auth="rlc", profiles=RL)
case("rl-mfa-ip", "POST", "/api/v1/users/signin/2fa", {"challengeToken": "a", "code": "123456"}, repeat=3, profiles=RL)
case("rl-forgot-identifier", "POST", "/api/v1/users/password/forgot", {"identifier": "Someone "}, repeat=3, profiles=RL)
case("rl-forgot-other-identifier", "POST", "/api/v1/users/password/forgot", {"identifier": "other"}, profiles=RL)
case("rl-reset-ip", "POST", "/api/v1/users/password/reset", {"token": "x", "newPassword": "New-password-1", "confirmPassword": "New-password-1"}, repeat=3, profiles=RL)
case("rl-email-user", "POST", "/api/v1/email", {"to": "a@b.cd", "subject": "s", "message": "m"}, auth="rlc", repeat=3, profiles=RL)

# --- retry job (variant local:emailretry) ----------------------------------------------------
RT = ["local:emailretry"]
# Outbox reads of this variant compare the distinct entries (the delayed first send may land too).
case("retry-signin-admin", "POST", "/api/v1/users/signin", {"username": "admin", "password": "LocalDemoAdmin123!"}, save={"rta": "token"}, profiles=RT)
case("retry-forgot", "POST", "/api/v1/users/password/forgot", {"identifier": "client"}, headers={"X-Request-Id": "parity-retry-1"}, profiles=RT)
case("retry-outbox-before", "GET", "/api/v1/users/2fa/status", auth="rta", profiles=RT,
     # A new id: the first send, delayed at random by 10 s to 10 min, no longer finds the event.
     sql=["UPDATE email_event SET id = id + 1000, updated_at = now() - interval '21 minutes', created_at = created_at - interval '21 minutes'"])
case("retry-outbox-after", "GET", OUT, auth="rta", dedupe=True, wait=12, profiles=RT)
db("retry-events", EVENTS_EXACT.format(u="client") , profiles=RT)
case("retry-failed-not-due", "GET", OUT, auth="rta", dedupe=True, profiles=RT,
     sql=["UPDATE email_event SET status = 'FAILED', attempts = 2, next_attempt_at = now() + interval '1 hour'"])
case("retry-failed-due", "GET", OUT, auth="rta", dedupe=True, wait=12, profiles=RT,
     sql=["UPDATE email_event SET next_attempt_at = now() - interval '1 second'"])
db("retry-failed-due-events", EVENTS_EXACT.format(u="client"), profiles=RT)
case("retry-exhausted", "GET", OUT, auth="rta", dedupe=True, wait=12, profiles=RT,
     sql=["UPDATE email_event SET status = 'FAILED', attempts = 5, next_attempt_at = now() - interval '1 second'"])
db("retry-exhausted-events", EVENTS_EXACT.format(u="client"), profiles=RT)

here = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(here, "..", "cases", "20-mfa-reset-email.json"), "w") as handle:
    json.dump(cases, handle, indent=1, ensure_ascii=False)
    handle.write("\n")
print(len(cases), "cases")
