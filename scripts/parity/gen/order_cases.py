#!/usr/bin/env python3
"""Writes scripts/parity/cases/50-orders.json: checkout, order status changes, payments, refunds,
fulfilment, notifications and the event feed (slice 6). Only the local profile has service tokens
and a payment secret, so the cases run there. Each side's ledger is warehouse_mock.Ledger."""

import json
import re
import os

JSON = {"Content-Type": "application/json"}
WAREHOUSE = {"X-Service-Token": "local-warehouse-token", "Content-Type": "application/json"}
PAYMENT = {"X-Service-Token": "local-payment-token", "Content-Type": "application/json"}
NOTIFY = {"X-Service-Token": "local-notification-token"}
SECRET = "local-payment-webhook-secret"
ADDRESS = {"street": "Main 1", "city": "Warsaw", "state": "Mazowieckie", "zipCode": "00-001",
           "country": "Poland"}
US_ADDRESS = {"street": "1 Elm", "city": "Austin", "state": "TX", "zipCode": "73301", "country": "Atlantis"}
cases = []


def case(name, method, path, body=None, auth=None, headers=None, **extra):
    entry = {"name": f"order-{name}", "method": method, "path": path, "profiles": ["local"]}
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
    cases.append({"name": f"order-{name}", "db": query, "profiles": ["local"]})


def payment(name, order_var, body, sign=(SECRET, 0), **extra):
    case(name, "POST", f"/internal/v1/orders/{{{{{order_var}}}}}/payment", body, headers=PAYMENT,
         sign=list(sign) if sign else None, **extra)
    if not sign:
        del cases[-1]["sign"]


def checkout(name, user, address=ADDRESS, key=None, save=None):
    headers = {"Idempotency-Key": key} if key else None
    case(name, "POST", "/api/v1/orders", address, auth=user, headers=headers, save=save or {})


def add(name, user, product_var, quantity):
    case(name, "POST", "/api/v1/cart/items", f'{{"productId": {{{{{product_var}}}}}, "quantity": {quantity}}}',
         auth=user)


# Users and products of our own.
case("signin-admin", "POST", "/api/v1/users/signin",
     {"username": "admin", "password": "LocalDemoAdmin123!"}, save={"oadm": "token"})
for n in (1, 2):
    case(f"signup-{n}", "POST", "/api/v1/users/signup",
         {"username": f"orderuser{n}", "email": f"orderuser{n}@example.com", "password": f"Order-pass-{n}",
          "firstName": "Orda", "lastName": "Buyer"})
    case(f"signin-{n}", "POST", "/api/v1/users/signin",
         {"username": f"orderuser{n}", "password": f"Order-pass-{n}"}, save={f"o{n}": "token"})
case("product", "POST", "/api/v1/products",
     {"name": "Order Lamp", "description": "A lamp to order", "price": 25.00, "stockQuantity": 20,
      "category": "Home", "imageUrl": "https://example.com/lamp.png"}, auth="oadm", save={"op": "id"})
case("product-2", "POST", "/api/v1/products",
     {"name": "Order Bulb", "description": "A bulb to order", "price": 3.33, "stockQuantity": 5,
      "category": "Home", "imageUrl": "https://example.com/bulb.png"}, auth="oadm", save={"ob": "id"})
case("ledger-after-products", "GET", "/api/v1/products/{{op}}", auth="oadm", wait=1)
case("internal-products", "GET", "/internal/v1/products?ids={{ob}},{{op}},999999",
     headers={"X-Service-Token": "local-warehouse-token"})
case("internal-products-all", "GET", "/internal/v1/products",
     headers={"X-Service-Token": "local-warehouse-token"})
case("internal-products-bad", "GET", "/internal/v1/products?ids=1,x",
     headers={"X-Service-Token": "local-warehouse-token"})
case("internal-products-payment", "GET", "/internal/v1/products",
     headers={"X-Service-Token": "local-payment-token"})

# Checkout validation.
case("anonymous", "POST", "/api/v1/orders", ADDRESS)
case("no-body", "POST", "/api/v1/orders", auth="o1", headers=JSON)
case("empty-body", "POST", "/api/v1/orders", {}, auth="o1")
case("blank-fields", "POST", "/api/v1/orders",
     {"street": " ", "city": "", "state": None, "zipCode": "1234", "country": " "}, auth="o1")
case("long-street", "POST", "/api/v1/orders", dict(ADDRESS, street="S" * 256), auth="o1")
case("wrong-type", "POST", "/api/v1/orders", dict(ADDRESS, zipCode=12345), auth="o1")
case("zip-plus4", "POST", "/api/v1/orders", dict(ADDRESS, zipCode="12345-6789"), auth="o1")
checkout("empty-cart", "o1")
checkout("bad-key", "o1", key="short")
checkout("bad-key-chars", "o1", key="abc def ghi")

# A plain order with an idempotency key, then replays.
add("add-lamp", "o1", "op", 2)
add("add-bulb", "o1", "ob", 3)
checkout("create", "o1", key="order-key-0001", save={"order1": "id"})
case("ledger-create", "GET", "/api/v1/orders/{{order1}}", auth="o1")
cases.append({"name": "order-ledger-calls", "ledger": True, "profiles": ["local"]})
checkout("replay", "o1", key="order-key-0001")
checkout("replay-other-address", "o1", address=US_ADDRESS, key="order-key-0001")
checkout("after-create-empty", "o1")
case("cart-after", "GET", "/api/v1/cart", auth="o1")
case("product-after", "GET", "/api/v1/products/{{ob}}", auth="o1")

# Insufficient stock (projection) and the ledger's own refusal.
add("add-bulbs", "o2", "ob", 2)
case("bulb-stock-drop", "GET", "/api/v1/products/{{ob}}", auth="o2",
     sql=["UPDATE products SET stock_quantity = 1 WHERE id = {{ob}}"])
checkout("short-projection", "o2")
case("bulb-stock-back", "GET", "/api/v1/products/{{ob}}", auth="o2",
     sql=["UPDATE products SET stock_quantity = 2 WHERE id = {{ob}}"])
case("ledger-down", "GET", "/api/v1/cart", auth="o2", ledger_mode="error")
checkout("ledger-unavailable", "o2")
case("ledger-up", "GET", "/api/v1/cart", auth="o2", ledger_mode="ok")
cases.append({"name": "order-ledger-calls-2", "ledger": True, "profiles": ["local"]})
case("clear-o2", "DELETE", "/api/v1/cart", auth="o2")

# Reading orders.
case("list", "GET", "/api/v1/orders", auth="o1")
case("list-status", "GET", "/api/v1/orders?status=PENDING&size=1", auth="o1")
case("list-bad-status", "GET", "/api/v1/orders?status=NOPE", auth="o1")
case("list-negative-page", "GET", "/api/v1/orders?page=-1", auth="o1")
case("list-zero-size", "GET", "/api/v1/orders?size=0", auth="o1")
case("list-other-user", "GET", "/api/v1/orders", auth="o2")
case("get", "GET", "/api/v1/orders/{{order1}}", auth="o1")
case("get-other-user", "GET", "/api/v1/orders/{{order1}}", auth="o2")
case("get-admin", "GET", "/api/v1/orders/{{order1}}", auth="oadm")
case("get-missing", "GET", "/api/v1/orders/999999", auth="o1")
case("get-bad-id", "GET", "/api/v1/orders/abc", auth="o1")
case("admin-list-forbidden", "GET", "/api/v1/orders/admin", auth="o1")
case("admin-list", "GET", "/api/v1/orders/admin?status=PENDING&size=100", auth="oadm", unordered_page=True)

# Status changes.
case("status-forbidden", "PUT", "/api/v1/orders/{{order1}}/status", '"PAID"', auth="o1")
case("status-bad", "PUT", "/api/v1/orders/{{order1}}/status", '"BOGUS"', auth="oadm")
case("status-object", "PUT", "/api/v1/orders/{{order1}}/status", '{"status": "PAID"}', auth="oadm")
case("status-null", "PUT", "/api/v1/orders/{{order1}}/status", 'null', auth="oadm")
case("status-pending", "PUT", "/api/v1/orders/{{order1}}/status", '"PENDING"', auth="oadm")
case("status-missing", "PUT", "/api/v1/orders/999999/status", '"PAID"', auth="oadm")

# A coupon, VAT and the customer's cancel.
case("coupon", "POST", "/api/v1/admin/coupons",
     {"code": "ORDER10", "type": "PERCENTAGE", "value": 10, "perUserLimit": 5}, auth="oadm")
add("add-for-coupon", "o2", "op", 1)
case("apply-coupon", "PUT", "/api/v1/cart/coupon", {"code": "order10"}, auth="o2")
checkout("coupon-order", "o2", save={"order2": "id"})
case("coupon-after", "GET", "/api/v1/admin/coupons", auth="oadm")
case("cancel-other", "POST", "/api/v1/orders/{{order2}}/cancel", auth="o1")
case("cancel", "POST", "/api/v1/orders/{{order2}}/cancel", auth="o2")
case("cancel-again", "POST", "/api/v1/orders/{{order2}}/cancel", auth="o2")
case("coupon-released", "GET", "/api/v1/admin/coupons", auth="oadm")

# Gift card and points: a fully tendered order is paid after commit.
case("gift-card", "POST", "/api/v1/admin/gift-cards", {"amount": 30, "recipientUsername": "orderuser2"},
     auth="oadm", save={"gc": "code"})
add("add-for-tenders", "o2", "op", 1)
case("apply-gift-card", "PUT", "/api/v1/cart/gift-card", '{"code": "{{gc}}"}', auth="o2")
checkout("tendered-order", "o2", save={"order3": "id"})
case("tendered-paid", "GET", "/api/v1/orders/{{order3}}", auth="o2")
case("gift-card-after", "GET", "/api/v1/gift-cards/{{gc}}", auth="o2")
case("loyalty-after-tender", "GET", "/api/v1/loyalty/account", auth="o2")
case("loyalty-tx-after-tender", "GET", "/api/v1/loyalty/transactions", auth="o2")

# Payment results.
payment("pay-unsigned", "order1", {"requestId": "11111111-1111-4111-8111-111111111111"}, sign=None)
payment("pay-old-signature", "order1", {"requestId": "11111111-1111-4111-8111-111111111111"},
        sign=(SECRET, -1000))
payment("pay-malformed", "order1", "[1]")
payment("pay-invalid", "order1", {"amount": -1, "currency": "usd", "status": "CAPTURED"})
payment("pay-bad-status", "order1", {"status": "DONE"})
payment("pay-failed-no-code", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111111", "paymentId": "22222222-2222-4222-8222-222222222222",
    "status": "FAILED", "amount": 1})
payment("pay-wrong-amount", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111111", "paymentId": "22222222-2222-4222-8222-222222222222",
    "status": "CAPTURED", "amount": "1.5"})
payment("pay-failed", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111112", "paymentId": "22222222-2222-4222-8222-222222222223",
    "status": "FAILED", "amount": 59.99, "failureCode": "card_declined"})
payment("pay-missing-order", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111113", "paymentId": "22222222-2222-4222-8222-222222222224",
    "status": "CAPTURED", "amount": 59.99})
cases[-1]["path"] = "/internal/v1/orders/999999/payment"
payment("pay-captured", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111114", "paymentId": "22222222-2222-4222-8222-222222222225",
    "status": "CAPTURED", "amount": 59.99, "currency": "EUR"})
payment("pay-replay", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111114", "paymentId": "22222222-2222-4222-8222-222222222225",
    "status": "CAPTURED", "amount": 59.99})
payment("pay-replay-different", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111114", "paymentId": "22222222-2222-4222-8222-222222222226",
    "status": "CAPTURED", "amount": 59.99})
payment("pay-second-capture", "order1", {
    "requestId": "11111111-1111-4111-8111-111111111115", "paymentId": "22222222-2222-4222-8222-222222222226",
    "status": "CAPTURED", "amount": 59.99})
case("paid", "GET", "/api/v1/orders/{{order1}}", auth="o1")
case("loyalty-earned", "GET", "/api/v1/loyalty/account", auth="o1")
case("pay-wrong-token", "POST", "/internal/v1/orders/{{order1}}/payment", "{}", headers=WAREHOUSE)

# Internal reads.
case("internal-get", "GET", "/internal/v1/orders/{{order1}}", headers={"X-Service-Token": "local-warehouse-token"})
case("internal-get-payment", "GET", "/internal/v1/orders/{{order1}}", headers={"X-Service-Token": "local-payment-token"})
case("internal-get-no-token", "GET", "/internal/v1/orders/{{order1}}")
case("internal-get-missing", "GET", "/internal/v1/orders/999999", headers={"X-Service-Token": "local-warehouse-token"})
case("internal-ids", "GET", "/internal/v1/orders?ids={{order2}},{{order1}},999999",
     headers={"X-Service-Token": "local-warehouse-token"}, sort_items=True)
case("internal-page", "GET", "/internal/v1/orders?status=PAID&fulfilment=NONE&size=500",
     headers={"X-Service-Token": "local-warehouse-token"}, sort_items=True)
case("internal-page-bad", "GET", "/internal/v1/orders?status=PAYED",
     headers={"X-Service-Token": "local-warehouse-token"})
case("by-reservation-missing", "GET", "/internal/v1/orders/by-reservation/33333333-3333-4333-8333-333333333333",
     headers={"X-Service-Token": "local-warehouse-token"})
case("by-reservation-bad", "GET", "/internal/v1/orders/by-reservation/nope",
     headers={"X-Service-Token": "local-warehouse-token"})

# Fulfilment.
for name, body in [("fulfil-empty", {}), ("fulfil-none", {"state": "NONE"}), ("fulfil-bad", {"state": "LOST"}),
                   ("fulfil-skip", {"state": "PICKED"}), ("fulfil-await", {"state": "AWAITING_PICK"}),
                   ("fulfil-await-again", {"state": "AWAITING_PICK"})]:
    case(name, "PUT", "/internal/v1/orders/{{order1}}/fulfilment", body, headers=WAREHOUSE)
case("status-while-fulfilled", "PUT", "/api/v1/orders/{{order1}}/status", '"SHIPPED"', auth="oadm")
case("cancel-while-awaiting", "GET", "/api/v1/orders/{{order1}}", auth="o1")
for state in ("PICKED", "PACKED", "SHIPPED", "DELIVERED"):
    case(f"fulfil-{state.lower()}", "PUT", "/internal/v1/orders/{{order1}}/fulfilment", {"state": state},
         headers=WAREHOUSE)
case("cancel-delivered", "POST", "/api/v1/orders/{{order1}}/cancel", auth="o1")

# Refunds.
case("refund-invalid", "POST", "/internal/v1/orders/{{order1}}/refunds",
     {"amount": 0.001, "reference": " "}, headers=WAREHOUSE)
case("refund-too-much", "POST", "/internal/v1/orders/{{order1}}/refunds",
     {"requestId": "44444444-4444-4444-8444-444444444441", "amount": 100, "reference": "RMA-1"}, headers=WAREHOUSE)
case("refund", "POST", "/internal/v1/orders/{{order1}}/refunds",
     {"requestId": "44444444-4444-4444-8444-444444444442", "amount": 5.5, "reference": " RMA-2 "}, headers=WAREHOUSE)
case("refund-replay", "POST", "/internal/v1/orders/{{order1}}/refunds",
     {"requestId": "44444444-4444-4444-8444-444444444442", "amount": "5.50", "reference": "RMA-2"}, headers=WAREHOUSE)
case("refund-replay-different", "POST", "/internal/v1/orders/{{order1}}/refunds",
     {"requestId": "44444444-4444-4444-8444-444444444442", "amount": 6, "reference": "RMA-2"}, headers=WAREHOUSE)
case("refund-pending", "POST", "/internal/v1/orders/{{order3}}/refunds",
     {"requestId": "44444444-4444-4444-8444-444444444443", "amount": 1, "reference": "RMA-3"}, headers=WAREHOUSE)
case("refund-rest", "POST", "/internal/v1/orders/{{order1}}/refunds",
     {"requestId": "44444444-4444-4444-8444-444444444444", "amount": 54.49, "reference": "RMA-4"}, headers=WAREHOUSE)
case("refunded", "GET", "/api/v1/orders/{{order1}}", auth="o1")
case("loyalty-revoked", "GET", "/api/v1/loyalty/transactions", auth="o1")

# Warehouse cancel of a paid, released order: the card refund goes out.
add("add-for-warehouse", "o1", "op", 1)
checkout("warehouse-order", "o1", save={"order4": "id"})
payment("pay-warehouse-order", "order4", {
    "requestId": "11111111-1111-4111-8111-111111111116", "paymentId": "22222222-2222-4222-8222-222222222227",
    "status": "CAPTURED", "amount": "25.00"})
case("warehouse-cancel-early", "POST", "/internal/v1/orders/{{order4}}/warehouse-cancel", headers=WAREHOUSE)
case("fulfil-order4", "PUT", "/internal/v1/orders/{{order4}}/fulfilment", {"state": "AWAITING_PICK"},
     headers=WAREHOUSE)
case("warehouse-cancel", "POST", "/internal/v1/orders/{{order4}}/warehouse-cancel", headers=WAREHOUSE)
case("warehouse-cancelled", "GET", "/api/v1/orders/{{order4}}", auth="o1")

# Reservation expiry through the admin time control.
add("add-for-expiry", "o1", "ob", 1)
checkout("expiry-order", "o1", save={"order5": "id"})
case("expire-forbidden", "POST", "/api/v1/admin/orders/{{order5}}/expire-reservation", auth="o1")
case("expire", "POST", "/api/v1/admin/orders/{{order5}}/expire-reservation", auth="oadm")
case("expire-again", "POST", "/api/v1/admin/orders/{{order5}}/expire-reservation", auth="oadm")
case("expire-missing", "POST", "/api/v1/admin/orders/999999/expire-reservation", auth="oadm")
cases.append({"name": "order-ledger-calls-3", "ledger": True, "profiles": ["local"]})

# Admin status changes publish their events.
add("add-for-admin", "o1", "op", 1)
checkout("admin-order", "o1", save={"order6": "id"})
case("admin-paid", "PUT", "/api/v1/orders/{{order6}}/status", '"PAID"', auth="oadm")
case("admin-paid-again", "PUT", "/api/v1/orders/{{order6}}/status", '"PAID"', auth="oadm")
case("admin-pending", "PUT", "/api/v1/orders/{{order6}}/status", '"PENDING"', auth="oadm")
case("admin-shipped", "PUT", "/api/v1/orders/{{order6}}/status", '1', auth="oadm")
case("admin-delivered", "PUT", "/api/v1/orders/{{order6}}/status", '"DELIVERED"', auth="oadm")
case("admin-cancel-delivered", "PUT", "/api/v1/orders/{{order6}}/status", '"CANCELLED"', auth="oadm")

# Warehouse notifications.
for name, body in [
    ("notify-empty", {}),
    ("notify-bad-template", {"requestId": "55555555-5555-4555-8555-555555555551", "username": "orderuser1",
                             "template": "GENERIC"}),
    ("notify-unknown-template", {"requestId": "55555555-5555-4555-8555-555555555551", "username": "orderuser1",
                                 "template": "NOPE"}),
    ("notify-missing-property", {"requestId": "55555555-5555-4555-8555-555555555551", "username": "orderuser1",
                                 "template": "ORDER_SHIPPED", "properties": {"orderId": "1"}}),
    ("notify-number-property", {"requestId": "55555555-5555-4555-8555-555555555551", "username": "orderuser1",
                                "template": "ORDER_DELIVERED", "properties": {"orderId": 1}}),
    ("notify-unknown-user", {"requestId": "55555555-5555-4555-8555-555555555551", "username": "nobody-here",
                             "template": "ORDER_DELIVERED", "properties": {"orderId": "1"}}),
    ("notify", {"requestId": "55555555-5555-4555-8555-555555555552", "username": "orderuser1",
                "template": "ORDER_SHIPPED", "properties": {"orderId": "1", "carrier": "DHL",
                                                            "trackingNumber": "T-1"}}),
    ("notify-repeat", {"requestId": "55555555-5555-4555-8555-555555555552", "username": "orderuser1",
                       "template": "ORDER_SHIPPED", "properties": {"orderId": "1", "carrier": "DHL",
                                                                   "trackingNumber": "T-1"}}),
]:
    case(name, "POST", "/internal/v1/notifications", body, headers=WAREHOUSE)
case("notify-wrong-caller", "POST", "/internal/v1/notifications", {}, headers=NOTIFY)

# The event feed.
feed = {"X-Service-Token": "local-payment-token"}
for name, query in [("feed-bad-after", "after=-1"), ("feed-bad-after-text", "after=x"),
                    ("feed-bad-limit", "limit=0"), ("feed-big-limit", "limit=201"),
                    ("feed-bad-type", "types=order.paid,nope"), ("feed-empty-type", "types=order.paid,"),
                    ("feed-page", "limit=3"), ("feed-types", "types=card-refund.requested,%20stock.restore-requested"),
                    ("feed-after", "after=5&limit=2"), ("feed-far", "after=100000")]:
    case(name, "GET", f"/internal/v1/events?{query}", headers=feed)
case("feed-warehouse", "GET", "/internal/v1/events?limit=200", headers={"X-Service-Token": "local-warehouse-token"})
case("feed-notification", "GET", "/internal/v1/events", headers=NOTIFY)

# What the database holds.
db("domain-events", "SELECT sequence, feed_position IS NOT NULL, type, username, "
   "regexp_replace(regexp_replace(payload, '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', "
   "'<uuid>', 'g'), '\\d{4}-\\d\\d-\\d\\dT[0-9:.]+Z', '<instant>', 'g'), "
   "request_id IS NOT NULL, trace_id IS NOT NULL, span_id IS NOT NULL, published_at IS NULL "
   "FROM domain_events ORDER BY sequence")
db("orders", "SELECT id, username, status, total_amount, subtotal_amount, discount_amount, coupon_code, "
   "refunded_amount, tax_country, tax_rate, tax_amount, net_amount, gift_card_amount, points_redeemed, "
   "points_amount, inventory_state, fulfilment_state, reservation_expires_at IS NOT NULL, "
   "stock_reservation_id IS NOT NULL, street, city, state, zip_code, country FROM orders "
   "WHERE username LIKE 'orderuser%' ORDER BY id")
db("order-items", "SELECT i.id, i.order_id, i.product_id, i.quantity, i.price FROM order_items i "
   "JOIN orders o ON o.id = i.order_id WHERE o.username LIKE 'orderuser%' ORDER BY i.id")
db("idempotency-keys", "SELECT username, idempotency_key, request_hash, order_id FROM order_idempotency_keys ORDER BY id")
db("payments", "SELECT order_id, payment_id, status, amount, currency, failure_code FROM order_payments ORDER BY id")
db("payment-notifications", "SELECT request_id, order_id, payment_id, status, order_status "
   "FROM payment_notifications ORDER BY id")
db("card-refunds", "SELECT request_id, order_id, payment_id, amount, reason FROM card_refund_requests ORDER BY order_id, amount")
db("refunds", "SELECT order_id, request_id, amount, reference, tax_amount FROM order_refunds ORDER BY id")
db("coupon-redemptions", "SELECT c.code, c.redemption_count, (SELECT count(*) FROM coupon_redemptions r "
   "WHERE r.coupon_id = c.id) FROM coupons c WHERE c.code = 'ORDER10'")
db("loyalty", "SELECT username, type, points, balance_after, order_id IS NOT NULL, reference "
   "FROM loyalty_transactions WHERE username LIKE 'orderuser%' ORDER BY id")
db("loyalty-accounts", "SELECT username, balance, lifetime_earned FROM loyalty_accounts "
   "WHERE username LIKE 'orderuser%' ORDER BY username")
db("gift-card-ledger", "SELECT t.type, t.amount, t.balance_after, t.order_id IS NOT NULL, t.reference, t.actor "
   "FROM gift_card_transactions t JOIN gift_cards g ON g.id = t.gift_card_id "
   "WHERE g.recipient_username = 'orderuser2' ORDER BY t.id")
db("claims", "SELECT count(*) FROM stock_reservation_claims")
db("emails", "SELECT type, recipient_email, request_id IS NOT NULL FROM email_event e "
   "JOIN app_user u ON u.id = e.user_id WHERE u.username LIKE 'orderuser%' ORDER BY e.type, e.request_id")
db("products", "SELECT id, stock_quantity, stock_ledger_version FROM products "
   "WHERE name IN ('Order Lamp', 'Order Bulb') ORDER BY id")

# Erasing a user cancels their open orders.
add("add-for-erasure", "o2", "op", 1)
checkout("erasure-order", "o2", save={"order7": "id"})
case("erase", "DELETE", "/api/v1/users/orderuser2", auth="oadm")
db("after-erasure", "SELECT type, username FROM domain_events WHERE username = 'orderuser2' "
   "AND type IN ('order.cancelled', 'stock.restore-requested') ORDER BY sequence")
db("orders-after-erasure", "SELECT count(*) FROM orders WHERE username = 'orderuser2'")

# A single order's items come in the plan's row order, which follows each database's statistics
# (PORTING.md section 9): reads of one order compare the items as a set.
SINGLE_ORDER_READS = re.compile(r"^/(api|internal)/v1/orders/\{\{[a-z0-9_]+\}\}$")
for entry in cases:
    if entry.get("method") == "GET" and SINGLE_ORDER_READS.match(entry.get("path", "")):
        entry["sort_items"] = True

target = os.path.join(os.path.dirname(__file__), "..", "cases", "50-orders.json")
with open(target, "w") as out:
    json.dump(cases, out, indent=1, ensure_ascii=False)
    out.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(target)}")
