"""A deterministic stand-in for warehouse-service's stock ledger (/internal/v1/stock), one per side
of a parity run, so both backends talk to identical ledgers (scripts/parity/run.py).

Items, movements and idempotent adjustments behave like warehouse-service-rs; timestamps and ids
come from counters, so both sides see the same values. `mode` makes every call fail in one way:
"error" (500), "garbage" (200 with a body that is not JSON), "conflict" (409 without a message),
"unauthorized" (401), or "ok". Every request is recorded in `log` (method, path, body with the
random requestId masked, whether a bearer token came, the X-Request-Id presence), the first time
it is seen.
"""

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse


class Ledger:
    def __init__(self, token):
        self.token = token
        self.lock = threading.Lock()
        self.reset()

    def reset(self):
        with self.lock:
            self.items = {}
            self.movements = []
            self.clock = 0
            self.next_id = 1
            self.reservations = {}
            self.mode = "ok"
            self.log = []
            self.logged = set()

    def now(self):
        self.clock += 1
        # Alternate whole seconds and fractions with trailing zeros (Jackson drops them).
        fraction = "" if self.clock % 2 == 0 else ".120"
        return f"2026-11-30T10:{self.clock // 60:02d}:{self.clock % 60:02d}{fraction}"

    def movement(self, product_id, kind, delta, after, actor, reason, request_id):
        movement = {"id": self.next_id, "productId": product_id, "orderId": None, "type": kind,
                    "delta": delta, "quantityAfter": after, "actor": actor, "reason": reason,
                    "requestId": request_id, "createdAt": self.now()}
        self.next_id += 1
        self.movements.append(movement)
        return movement

    def handle(self, method, path, query, headers, body):
        masked = dict(body) if isinstance(body, dict) else body
        if isinstance(masked, dict) and "requestId" in masked and masked.get("requestId"):
            masked["requestId"] = "<uuid>"
        if isinstance(masked, dict) and masked.get("reservationId"):
            masked["reservationId"] = "<uuid>"
        path_for_log = "/".join("<uuid>" if len(p) == 36 and p.count("-") == 4 else p for p in path.split("/"))
        entry = {"method": method, "path": path_for_log, "query": query, "body": masked,
                 "bearer": headers.get("Authorization", "").startswith("Bearer "),
                 "requestId": bool(headers.get("X-Request-Id")),
                 "traceparent": bool(headers.get("traceparent"))}
        # Retries of a refused command repeat on each side's own schedule: log each call once.
        key = json.dumps(entry, sort_keys=True)
        if key not in self.logged:
            self.logged.add(key)
            self.log.append(entry)
        if self.token and headers.get("Authorization") != f"Bearer {self.token}":
            return 401, {"message": "Unauthorized"}
        if not self.token and not headers.get("Authorization"):
            return 401, {"message": "Unauthorized"}
        if self.mode == "error":
            return 500, {"message": "boom"}
        if self.mode == "garbage":
            return 200, "not json"
        if self.mode == "conflict":
            return 409, {}
        if self.mode == "unauthorized":
            return 401, {"message": "Unauthorized"}
        parts = path.strip("/").split("/")
        if parts[:3] != ["internal", "v1", "stock"]:
            return 404, {"message": "Not found"}
        rest = parts[3:]
        if rest[:1] == ["items"] and len(rest) == 2:
            product_id = int(rest[1])
            if method == "PUT":
                if product_id in self.items:
                    item = self.items[product_id]
                    return 200, {"productId": product_id, "quantity": item["quantity"],
                                 "ledgerVersion": item["version"]}
                quantity = body.get("initialQuantity") or 0
                self.items[product_id] = {"quantity": quantity, "version": 1, "requests": {}}
                self.movement(product_id, "INITIAL_STOCK", quantity, quantity, body.get("actor"),
                              "Initial stock", None)
                return 201, {"productId": product_id, "quantity": quantity, "ledgerVersion": 1}
            if method == "DELETE":
                self.items.pop(product_id, None)
                self.movements = [m for m in self.movements if m["productId"] != product_id]
                return 204, None
        if rest == ["adjustments"] and method == "POST":
            product_id = body.get("productId")
            item = self.items.get(product_id)
            if item is None:
                return 404, {"message": "Product not found", "productId": product_id}
            request_id = body.get("requestId")
            prior = item["requests"].get(request_id)
            if prior is not None:
                if prior["delta"] != body.get("delta") or prior["reason"] != body.get("reason"):
                    return 409, {"message": "requestId already used with different payload"}
                return 201, dict(prior, ledgerVersion=item["version"])
            after = item["quantity"] + body.get("delta", 0)
            if after < 0:
                return 409, {"message": "Insufficient stock", "productId": product_id}
            item["quantity"] = after
            item["version"] += 1
            movement = self.movement(product_id, "ADMIN_ADJUSTMENT", body.get("delta"), after,
                                     body.get("actor"), body.get("reason"), request_id)
            item["requests"][request_id] = movement
            return 201, dict(movement, ledgerVersion=item["version"])
        if rest == ["reservations"] and method == "POST":
            # All or nothing; 404 for an unknown product, 409 for the first short one.
            lines = body.get("lines") or []
            for line in lines:
                item = self.items.get(line.get("productId"))
                if item is None:
                    return 404, {"message": "Stock item not found", "productId": line.get("productId")}
                if item["quantity"] < line.get("quantity", 0):
                    return 409, {"message": "Insufficient stock", "productId": line.get("productId")}
            reserved = []
            for line in lines:
                item = self.items[line["productId"]]
                item["quantity"] -= line["quantity"]
                item["version"] += 1
                self.movement(line["productId"], "ORDER_DEDUCTED", -line["quantity"], item["quantity"],
                              body.get("username"), "Reservation", None)
                reserved.append({"productId": line["productId"], "quantity": line["quantity"],
                                 "quantityAfter": item["quantity"], "ledgerVersion": item["version"]})
            self.reservations[body.get("reservationId")] = {"lines": reserved, "status": "RESERVED"}
            return 201, {"reservationId": body.get("reservationId"), "status": "RESERVED", "lines": reserved}
        if rest[:1] == ["reservations"] and len(rest) == 3 and method == "POST":
            reservation = self.reservations.get(rest[1])
            if rest[2] == "confirm":
                if reservation is None:
                    return 404, {"message": "Reservation not found"}
                reservation["status"] = "CONFIRMED"
                return 200, {"reservationId": rest[1], "status": "CONFIRMED", "lines": reservation["lines"]}
            if rest[2] == "release":
                if reservation is not None and reservation["status"] == "RESERVED":
                    for line in reservation["lines"]:
                        item = self.items.get(line["productId"])
                        if item is not None:
                            item["quantity"] += line["quantity"]
                            item["version"] += 1
                    reservation["status"] = "RELEASED"
                return 200, {"reservationId": rest[1], "status": "RELEASED"}
        if rest == ["movements"] and method == "GET":
            product_id = int(query["productId"][0])
            page, size = int(query.get("page", ["0"])[0]), int(query.get("size", ["20"])[0])
            if product_id not in self.items:
                return 404, {"message": "Stock item not found", "productId": product_id}
            found = [m for m in reversed(self.movements) if m["productId"] == product_id]
            return 200, {"content": found[page * size:(page + 1) * size], "pageNumber": page,
                         "pageSize": size, "totalElements": len(found),
                         "totalPages": (len(found) + size - 1) // size}
        return 404, {"message": "Not found"}


def serve(port, ledger):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def respond(self):
            url = urlparse(self.path)
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length) if length else b""
            try:
                body = json.loads(raw) if raw else {}
            except ValueError:
                body = {}
            with ledger.lock:
                status, payload = ledger.handle(self.command, url.path, parse_qs(url.query),
                                                self.headers, body)
            data = b"" if payload is None else (payload.encode() if isinstance(payload, str)
                                                else json.dumps(payload).encode())
            self.send_response(status)
            if data:
                self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        do_GET = do_PUT = do_POST = do_DELETE = respond

    server = ThreadingHTTPServer(("0.0.0.0", port), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server
