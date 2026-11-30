#!/usr/bin/env python3
"""Writes scripts/parity/cases/95-grpc.json: awesome.inventory.v1.InventoryService and the
health service on each side's gRPC port (slice 12), through examples/grpc_probe.rs: auth,
validation, every RPC and its failures, the message size limit and the GRPC traffic rows."""

import json
import os

SESSION = "7a2b3c4d-5e6f-4a1b-8c9d-0e1f2a3b4c5d"
cases = []


def http(name, method, path, body=None, auth=None, **extra):
    entry = {"name": f"grpc-{name}", "method": method, "path": path, "profiles": ["local"]}
    if body is not None:
        entry["headers"] = {"Content-Type": "application/json"}
        entry["body"] = json.dumps(body)
    if auth:
        entry["auth"] = auth
    entry.update(extra)
    cases.append(entry)


def rpc(name, method, request=None, auth="radm", **extra):
    entry = {"name": f"grpc-{name}", "grpc": method, "request": request if request is not None else {},
             "profiles": ["local"]}
    if auth:
        entry["auth"] = auth
    entry.update(extra)
    cases.append(entry)


http("signin-admin", "POST", "/api/v1/users/signin", {"username": "admin", "password": "LocalDemoAdmin123!"},
     save={"radm": "token"})
http("signup", "POST", "/api/v1/users/signup",
     {"username": "grpcuser", "email": "grpcuser@example.com", "password": "Grpc-pass-1", "firstName": "Remo",
      "lastName": "Caller"})
http("signin", "POST", "/api/v1/users/signin", {"username": "grpcuser", "password": "Grpc-pass-1"},
     save={"rcli": "token"})
http("product", "POST", "/api/v1/products",
     {"name": "Grpc Lamp", "description": "A lamp", "price": 12.5, "stockQuantity": 7, "category": "Grpc",
      "imageUrl": "https://example.com/g.png"}, auth="radm", save={"rp": "id"})

# Authentication.
rpc("no-token", "GetStock", '{"product_id": {{rp}}}', auth=None, wait=1)
rpc("bad-token", "GetStock", '{"product_id": {{rp}}}', auth=None, metadata={"authorization": "Bearer nope"})
rpc("basic", "GetStock", '{"product_id": {{rp}}}', auth=None, metadata={"authorization": "Basic YWRtaW4="})
rpc("empty-bearer", "GetStock", '{"product_id": {{rp}}}', auth=None, metadata={"authorization": "Bearer "})
for method in ("GetStock", "ListInventory", "AdjustStock", "ListStockMovements"):
    rpc(f"customer-{method}", method, {}, auth="rcli")

# GetStock.
rpc("get", "GetStock", '{"product_id": {{rp}}}')
rpc("get-threshold", "GetStock", '{"product_id": {{rp}}, "low_stock_threshold": 7}')
rpc("get-threshold-zero", "GetStock", '{"product_id": {{rp}}, "low_stock_threshold": 0}')
rpc("get-zero", "GetStock", {"product_id": 0})
rpc("get-negative", "GetStock", {"product_id": -5})
rpc("get-missing", "GetStock", {"product_id": 9223372036854775807})
rpc("get-seeded", "GetStock", {"product_id": 1})

# ListInventory.
rpc("list-default", "ListInventory", {})
rpc("list-page", "ListInventory", {"page": 1, "size": 3})
rpc("list-size-zero", "ListInventory", {"size": 0})
rpc("list-size-101", "ListInventory", {"size": 101})
rpc("list-page-negative", "ListInventory", {"page": -1})
rpc("list-status-unknown", "ListInventory", {"status": 99})
rpc("list-status-unspecified", "ListInventory", {"status": 0})
rpc("list-low", "ListInventory", {"status": 2, "low_stock_threshold": 60, "size": 50})
rpc("list-out", "ListInventory", {"status": 3})
rpc("list-search", "ListInventory", {"search": "grpc"})
rpc("list-category", "ListInventory", {"category": "grpc"})
rpc("list-threshold-zero", "ListInventory", {"low_stock_threshold": 0})

# AdjustStock.
adjust = '{"product_id": {{rp}}, "delta": %s, "reason": "%s", "request_id": "%s"}'
rid = "11111111-2222-4333-8444-555555555555"
rpc("adjust", "AdjustStock", adjust % (3, "Recount", rid), save={"rmove": "response.id"})
rpc("adjust-replay", "AdjustStock", adjust % (3, "Recount", rid))
rpc("adjust-other-delta", "AdjustStock", adjust % (2, "Recount", rid))
rpc("adjust-other-reason", "AdjustStock", adjust % (3, "Changed", rid))
rpc("adjust-upper", "AdjustStock", adjust % (1, "Upper", "21111111-2222-4333-8444-55555555555A"))
rpc("adjust-zero", "AdjustStock", adjust % (0, "x", "31111111-2222-4333-8444-555555555555"))
rpc("adjust-blank", "AdjustStock", adjust % (1, " ", "41111111-2222-4333-8444-555555555555"))
rpc("adjust-long", "AdjustStock", adjust % (1, "x" * 501, "51111111-2222-4333-8444-555555555555"))
rpc("adjust-500", "AdjustStock", adjust % (1, "y" * 500, "51111111-2222-4333-8444-555555555556"))
rpc("adjust-short-uuid", "AdjustStock", adjust % (1, "x", "1-1-1-1-1"))
rpc("adjust-no-uuid", "AdjustStock", '{"product_id": {{rp}}, "delta": 1, "reason": "x"}')
rpc("adjust-braces", "AdjustStock", adjust % (1, "x", "{61111111-2222-4333-8444-555555555555}"))
rpc("adjust-product-zero", "AdjustStock", '{"product_id": 0, "delta": 1, "reason": "x", "request_id": "71111111-2222-4333-8444-555555555555"}')
rpc("adjust-missing", "AdjustStock", '{"product_id": 9223372036854775807, "delta": 1, "reason": "x", "request_id": "81111111-2222-4333-8444-555555555555"}')
rpc("adjust-insufficient", "AdjustStock", adjust % (-100000, "Too much", "91111111-2222-4333-8444-555555555555"))
rpc("adjust-min", "AdjustStock", adjust % (-2147483648, "Min", "a1111111-2222-4333-8444-555555555555"))
rpc("adjust-too-large", "AdjustStock", adjust % (1, "z" * 70000, "b1111111-2222-4333-8444-555555555555"))
rpc("adjust-too-large-no-token", "AdjustStock", adjust % (1, "z" * 70000, "b1111111-2222-4333-8444-555555555555"),
    auth=None)
rpc("get-after", "GetStock", '{"product_id": {{rp}}}')
http("rest-movements", "GET", "/api/v1/admin/inventory/{{rp}}/movements", auth="radm")

# ListStockMovements.
rpc("movements", "ListStockMovements", '{"product_id": {{rp}}}')
rpc("movements-page", "ListStockMovements", '{"product_id": {{rp}}, "page": 1, "size": 1}')
rpc("movements-zero", "ListStockMovements", {"product_id": 0})
rpc("movements-missing", "ListStockMovements", {"product_id": 9223372036854775807})
rpc("movements-size", "ListStockMovements", '{"product_id": {{rp}}, "size": 101}')

# Health.
rpc("health-no-token", "HealthCheck", {}, auth=None)
rpc("health-customer", "HealthCheck", {}, auth="rcli")
rpc("health", "HealthCheck", {})
rpc("health-service", "HealthCheck", {"service": "awesome.inventory.v1.InventoryService"})
rpc("health-unknown", "HealthCheck", {"service": "nope.Service"})

# Traffic rows.
traced = {"x-client-session-id": SESSION}
rpc("traced-get", "GetStock", '{"product_id": {{rp}}}', metadata=traced)
rpc("traced-missing", "GetStock", {"product_id": 9223372036854775807}, metadata=traced)
rpc("traced-customer", "GetStock", '{"product_id": {{rp}}}', auth="rcli", metadata=traced)
rpc("traced-no-token", "GetStock", '{"product_id": {{rp}}}', auth=None, metadata=traced)
rpc("traced-adjust", "AdjustStock", adjust % (1, "Traced", "c1111111-2222-4333-8444-555555555555"), metadata=traced)
rpc("traced-health", "HealthCheck", {}, metadata=traced)
rpc("traced-short-session", "GetStock", '{"product_id": {{rp}}}', metadata={"x-client-session-id": "short"})
cases.append({"name": "grpc-traffic-db", "profiles": ["local"], "wait": 2,
              "db": "SELECT method, path, status, client_session_id, owner_username, query_string, request_headers, "
                    "request_body, response_headers, request_content_type, response_content_type, "
                    "regexp_replace(response_body, '[0-9a-f-]{36}', '<uuid>', 'g') AS response_body, "
                    "response_body_original_length, request_body_original_length, request_body_stored_length "
                    "FROM traffic_log WHERE method = 'GRPC' ORDER BY path, status, response_body"})
http("traffic-logs", "GET", "/api/v1/traffic/logs?size=20", auth="radm",
     headers={"X-Client-Session-Id": SESSION})

out = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "cases", "95-grpc.json")
with open(out, "w", encoding="utf-8") as handle:
    json.dump(cases, handle, indent=1)
    handle.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(out)}")
