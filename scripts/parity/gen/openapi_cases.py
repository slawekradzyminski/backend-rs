#!/usr/bin/env python3
"""Writes scripts/parity/cases/97-openapi.json: springdoc's documents and Swagger UI (slice 13)
in every profile variant that changes them (rate limiting, outbox, legacy traffic access,
outbox access key)."""

import json
import os

PROFILES = ["local", "local:ratelimit", "docker", "local+server", "aitesters"]
ASSETS = ["index.html", "swagger-ui.css", "index.css", "favicon-32x32.png", "favicon-16x16.png",
          "swagger-ui-bundle.js", "swagger-ui-standalone-preset.js", "swagger-initializer.js",
          "oauth2-redirect.html", "oauth2-redirect.js", "swagger-ui.js", "swagger-ui-es-bundle.js",
          "swagger-ui-es-bundle-core.js"]
cases = []


def case(name, method, path, profiles=PROFILES, **extra):
    entry = {"name": f"openapi-{name}", "method": method, "path": path, "profiles": profiles}
    entry.update(extra)
    cases.append(entry)


case("json", "GET", "/v3/api-docs")
case("yaml", "GET", "/v3/api-docs.yaml", exact=True)
case("yaml-host", "GET", "/v3/api-docs.yaml", headers={"Host": "example.com:8443"}, exact=True)
case("json-host", "GET", "/v3/api-docs", headers={"Host": "example.com"})
case("config", "GET", "/v3/api-docs/swagger-config")
case("unknown-group", "GET", "/v3/api-docs/other")
case("post", "POST", "/v3/api-docs")
case("head", "HEAD", "/v3/api-docs")
for asset in ASSETS:
    case(f"ui-{asset}", "GET", f"/swagger-ui/{asset}", profiles=["local"], exact=True)
case("ui-missing", "GET", "/swagger-ui/missing.js", profiles=["local"])
case("ui-root", "GET", "/swagger-ui/", profiles=["local"])
case("ui-bare", "GET", "/swagger-ui", profiles=["local"])
case("ui-html-anonymous", "GET", "/swagger-ui.html", profiles=["local"])
case("signin", "POST", "/api/v1/users/signin", profiles=["local"],
     headers={"Content-Type": "application/json"},
     body=json.dumps({"username": "admin", "password": "LocalDemoAdmin123!"}), save={"oadm": "token"})
case("ui-html-admin", "GET", "/swagger-ui.html", profiles=["local"], auth="oadm")
case("prometheus-anonymous-status", "HEAD", "/actuator/prometheus")

out = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "cases", "97-openapi.json")
with open(out, "w", encoding="utf-8") as handle:
    json.dump(cases, handle, indent=1)
    handle.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(out)}")
