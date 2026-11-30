#!/usr/bin/env python3
"""Writes scripts/parity/cases/40-cart.json: cart, coupons, gift cards, loyalty points, VAT and
currencies (slice 5). The cases create their own product, coupons and gift cards, so they run in
every profile (docker has no demo data). Gift card codes are random; each side saves its own."""

import json
import os

JSON = {"Content-Type": "application/json"}
cases = []


def case(name, method, path, body=None, auth=None, **extra):
    entry = {"name": f"cart-{name}", "method": method, "path": path}
    if body is not None:
        entry["headers"] = JSON
        entry["body"] = body if isinstance(body, str) else json.dumps(body)
    if auth:
        entry["auth"] = auth
    entry.update(extra)
    cases.append(entry)


# Users and a product of our own.
case("signin-admin", "POST", "/api/v1/users/signin",
     {"username": "admin", "password": "LocalDemoAdmin123!"}, save={"kadm": "token"})
for n in (1, 2):
    case(f"signup-{n}", "POST", "/api/v1/users/signup",
         {"username": f"cartuser{n}", "email": f"cartuser{n}@example.com", "password": f"Cart-pass-{n}",
          "firstName": "Carta", "lastName": "Shopper"})
    case(f"signin-{n}", "POST", "/api/v1/users/signin",
         {"username": f"cartuser{n}", "password": f"Cart-pass-{n}"}, save={f"k{n}": "token"})
case("product", "POST", "/api/v1/products",
     {"name": "Cart Kettle", "description": "A kettle for the cart", "price": 40.00, "stockQuantity": 9,
      "category": "Kitchen", "imageUrl": "https://example.com/kettle.png"}, auth="kadm", save={"kp": "id"})
case("product-2", "POST", "/api/v1/products",
     {"name": "Cart Mug", "description": "A mug for the cart", "price": 7.5, "stockQuantity": 100,
      "category": "Kitchen", "imageUrl": "https://example.com/mug.png"}, auth="kadm", save={"km": "id"})

# Cart lines.
case("anonymous", "GET", "/api/v1/cart")
case("empty", "GET", "/api/v1/cart", auth="k1")
case("add-no-body", "POST", "/api/v1/cart/items", auth="k1", headers=JSON)
case("add-empty", "POST", "/api/v1/cart/items", {}, auth="k1")
case("add-nulls", "POST", "/api/v1/cart/items", {"productId": None, "quantity": 0}, auth="k1")
case("add-wrong-type", "POST", "/api/v1/cart/items", {"productId": "x", "quantity": 1}, auth="k1")
case("add-decimal-quantity", "POST", "/api/v1/cart/items", {"productId": 1, "quantity": 1.5}, auth="k1")
case("add-unknown", "POST", "/api/v1/cart/items", {"productId": 999999, "quantity": 1}, auth="k1")
case("add-too-many", "POST", "/api/v1/cart/items", '{"productId": {{kp}}, "quantity": 10}', auth="k1")
case("add", "POST", "/api/v1/cart/items", '{"productId": {{kp}}, "quantity": 2, "priceChanged": true}', auth="k1")
case("add-again", "POST", "/api/v1/cart/items", '{"productId": {{kp}}, "quantity": 1}', auth="k1")
case("add-over-stock", "POST", "/api/v1/cart/items", '{"productId": {{kp}}, "quantity": 7}', auth="k1")
case("add-mug", "POST", "/api/v1/cart/items", '{"productId": {{km}}, "quantity": 4}', auth="k1")
case("get", "GET", "/api/v1/cart", auth="k1")
case("update", "PUT", "/api/v1/cart/items/{{km}}", {"quantity": 2}, auth="k1")
case("update-negative", "PUT", "/api/v1/cart/items/{{km}}", {"quantity": -1}, auth="k1")
case("update-null", "PUT", "/api/v1/cart/items/{{km}}", {"quantity": None}, auth="k1")
case("update-over-stock", "PUT", "/api/v1/cart/items/{{kp}}", {"quantity": 10}, auth="k1")
case("update-missing", "PUT", "/api/v1/cart/items/999999", {"quantity": 1}, auth="k1")
case("update-bad-id", "PUT", "/api/v1/cart/items/abc", {"quantity": 1}, auth="k1")
case("remove-missing", "DELETE", "/api/v1/cart/items/999999", auth="k1")
case("price-changed", "GET", "/api/v1/cart", auth="k1",
     sql=["UPDATE products SET price = 42.00 WHERE id = {{kp}}"])
case("update-same", "PUT", "/api/v1/cart/items/{{km}}", {"quantity": 2}, auth="k1")
case("update-takes-price", "PUT", "/api/v1/cart/items/{{kp}}", {"quantity": 3}, auth="k1")
case("user2-add-zero-update", "POST", "/api/v1/cart/items", '{"productId": {{km}}, "quantity": 1}', auth="k2",
     sql=["UPDATE products SET price = 40.00 WHERE id = {{kp}}"])
case("user2-update-zero", "PUT", "/api/v1/cart/items/{{km}}", {"quantity": 0}, auth="k2")
case("user2-remove-again", "DELETE", "/api/v1/cart/items/{{km}}", auth="k2")
case("rows", "GET", "/api/v1/cart", auth="k2", db=(
    "SELECT username, product_id, quantity, price, version FROM cart_items "
    "WHERE username LIKE 'cartuser%' ORDER BY username, product_id"))

# Coupons (admin).
case("coupons-forbidden", "GET", "/api/v1/admin/coupons", auth="k1")
case("coupons-list", "GET", "/api/v1/admin/coupons?size=2", auth="kadm")
case("coupon-get-missing", "GET", "/api/v1/admin/coupons/999999", auth="kadm")
case("coupon-get-bad-id", "GET", "/api/v1/admin/coupons/abc", auth="kadm")
case("coupon-create-empty", "POST", "/api/v1/admin/coupons", {}, auth="kadm")
case("coupon-create-invalid", "POST", "/api/v1/admin/coupons",
     {"code": "a!", "type": "PERCENTAGE", "value": 0, "minOrderAmount": -1, "maxRedemptions": 0,
      "perUserLimit": 0, "description": "d" * 256}, auth="kadm")
case("coupon-create-digits", "POST", "/api/v1/admin/coupons",
     {"code": "DIGITS1", "type": "FIXED_AMOUNT", "value": 1.234}, auth="kadm")
case("coupon-create-bad-type", "POST", "/api/v1/admin/coupons",
     {"code": "BADTYPE", "type": "HALF", "value": 5}, auth="kadm")
case("coupon-create-bad-date", "POST", "/api/v1/admin/coupons",
     {"code": "BADDATE", "type": "PERCENTAGE", "value": 5, "validFrom": "tomorrow"}, auth="kadm")
case("coupon-create-percent-over", "POST", "/api/v1/admin/coupons",
     {"code": "OVER100", "type": "PERCENTAGE", "value": 150}, auth="kadm")
case("coupon-create-window", "POST", "/api/v1/admin/coupons",
     {"code": "WINDOW1", "type": "PERCENTAGE", "value": 5, "validFrom": "2030-01-02T00:00:00",
      "validUntil": "2030-01-01T00:00:00"}, auth="kadm")
# Lenient LocalDateTime: a trailing Z is dropped; offsets and a Z after a bare date are not read.
for suffix, stamps in (("z", ("2030-01-02T00:00:00.123Z", "2030-01-01T00:00Z")),
                       ("offset", ("2030-01-02T00:00:00+01:00", "2030-01-01T00:00:00")),
                       ("date-z", ("2030-01-02Z", "2030-01-01T00:00:00")),
                       ("lower-z", ("2030-01-02T00:00:00z", "2030-01-01T00:00:00"))):
    case(f"coupon-create-window-{suffix}", "POST", "/api/v1/admin/coupons",
         {"code": "WINDOW2", "type": "PERCENTAGE", "value": 5, "validFrom": stamps[0],
          "validUntil": stamps[1]}, auth="kadm")
case("coupon-create", "POST", "/api/v1/admin/coupons",
     {"code": " cart10 ", "description": "Ten percent", "type": "PERCENTAGE", "value": 10,
      "minOrderAmount": 20}, auth="kadm", save={"kc1": "id"})
case("coupon-create-duplicate", "POST", "/api/v1/admin/coupons",
     {"code": "CART10", "type": "FIXED_AMOUNT", "value": 5}, auth="kadm")
case("coupon-create-fixed", "POST", "/api/v1/admin/coupons",
     {"code": "CART-BIG", "type": "FIXED_AMOUNT", "value": 500, "minOrderAmount": 1000,
      "maxRedemptions": 3, "perUserLimit": 2, "active": True}, auth="kadm", save={"kc2": "id"})
case("coupon-create-future", "POST", "/api/v1/admin/coupons",
     {"code": "CART-LATER", "type": "PERCENTAGE", "value": 5, "validFrom": "2099-01-01T00:00:00"},
     auth="kadm", save={"kc3": "id"})
case("coupon-get", "GET", "/api/v1/admin/coupons/{{kc1}}", auth="kadm")
case("coupon-update-missing", "PUT", "/api/v1/admin/coupons/999999",
     {"code": "CART10", "type": "PERCENTAGE", "value": 10}, auth="kadm")
case("coupon-update-taken", "PUT", "/api/v1/admin/coupons/{{kc2}}",
     {"code": "cart10", "type": "PERCENTAGE", "value": 10}, auth="kadm")
case("coupon-update", "PUT", "/api/v1/admin/coupons/{{kc2}}",
     {"code": "CART-BIG", "type": "FIXED_AMOUNT", "value": 15.5, "minOrderAmount": 1000,
      "maxRedemptions": 3, "perUserLimit": 2}, auth="kadm")
case("coupon-update-percent-over", "PUT", "/api/v1/admin/coupons/{{kc2}}",
     {"code": "CART-BIG", "type": "PERCENTAGE", "value": 101}, auth="kadm")

# Coupons in the cart.
case("apply-coupon-empty-cart", "PUT", "/api/v1/cart/coupon", {"code": "CART10"}, auth="k2")
case("apply-coupon-blank", "PUT", "/api/v1/cart/coupon", {"code": " "}, auth="k1")
case("apply-coupon-long", "PUT", "/api/v1/cart/coupon", {"code": "C" * 65}, auth="k1")
case("apply-coupon-unknown", "PUT", "/api/v1/cart/coupon", {"code": "NOPE"}, auth="k1")
case("apply-coupon-minimum", "PUT", "/api/v1/cart/coupon", {"code": "cart-big"}, auth="k1")
case("apply-coupon-future", "PUT", "/api/v1/cart/coupon", {"code": "CART-LATER"}, auth="k1")
case("apply-coupon", "PUT", "/api/v1/cart/coupon", {"code": "cart10"}, auth="k1")
case("cart-with-coupon", "GET", "/api/v1/cart", auth="k1")
case("coupon-deactivate", "PUT", "/api/v1/admin/coupons/{{kc1}}",
     {"code": "CART10", "type": "PERCENTAGE", "value": 10, "minOrderAmount": 20, "active": False},
     auth="kadm")
case("cart-with-inactive-coupon", "GET", "/api/v1/cart", auth="k1")
case("coupon-reactivate", "PUT", "/api/v1/admin/coupons/{{kc1}}",
     {"code": "CART10", "type": "PERCENTAGE", "value": 10, "minOrderAmount": 20}, auth="kadm")
case("coupons-list-all", "GET", "/api/v1/admin/coupons?page=-1&size=500", auth="kadm")
case("coupon-delete-missing", "DELETE", "/api/v1/admin/coupons/999999", auth="kadm")
case("coupon-delete", "DELETE", "/api/v1/admin/coupons/{{kc3}}", auth="kadm")

# Gift cards (admin and lookup).
case("gc-issue-empty", "POST", "/api/v1/admin/gift-cards", {}, auth="kadm")
case("gc-issue-range", "POST", "/api/v1/admin/gift-cards", {"amount": 0.5, "note": "n" * 256}, auth="kadm")
case("gc-issue-high", "POST", "/api/v1/admin/gift-cards", {"amount": 1000.001}, auth="kadm")
case("gc-issue-past", "POST", "/api/v1/admin/gift-cards",
     {"amount": 10, "expiresAt": "2020-01-01T00:00:00"}, auth="kadm")
case("gc-issue-past-z", "POST", "/api/v1/admin/gift-cards",
     {"amount": 10, "expiresAt": "2020-01-01T00:00:00.000Z"}, auth="kadm")
case("gc-issue-unknown-recipient", "POST", "/api/v1/admin/gift-cards",
     {"amount": 10, "recipientUsername": "nobody-here"}, auth="kadm")
case("gc-issue", "POST", "/api/v1/admin/gift-cards",
     {"amount": 25, "recipientUsername": " cartuser1 ", "note": " For the kettle "}, auth="kadm",
     save={"g1": "code"})
case("gc-issue-2", "POST", "/api/v1/admin/gift-cards",
     {"amount": 500.5, "expiresAt": "2099-12-31T23:59:59", "recipientUsername": "  ", "note": ""},
     auth="kadm", save={"g2": "code"})
case("gc-issue-forbidden", "POST", "/api/v1/admin/gift-cards", {"amount": 10}, auth="k1")
case("gc-list", "GET", "/api/v1/admin/gift-cards?size=2", auth="kadm")
case("gc-list-active", "GET", "/api/v1/admin/gift-cards?status=ACTIVE&size=1", auth="kadm")
case("gc-list-trimmed", "GET", "/api/v1/admin/gift-cards?status=%20DISABLED%20", auth="kadm")
case("gc-list-bad-status", "GET", "/api/v1/admin/gift-cards?status=LOST", auth="kadm")
case("gc-list-bad-page", "GET", "/api/v1/admin/gift-cards?page=abc", auth="kadm")
case("gc-get", "GET", "/api/v1/admin/gift-cards/{{g1}}", auth="kadm")
case("gc-get-malformed", "GET", "/api/v1/admin/gift-cards/GC-1", auth="kadm")
case("gc-get-unknown", "GET", "/api/v1/admin/gift-cards/GC-AAAA-AAAA-AAAA", auth="kadm")
case("gc-lookup", "GET", "/api/v1/gift-cards/{{g1}}", auth="k2")
case("gc-lookup-malformed", "GET", "/api/v1/gift-cards/not-a-code", auth="k2")
case("gc-lookup-anonymous", "GET", "/api/v1/gift-cards/{{g1}}")

# Gift cards in the cart.
case("apply-gc-empty-cart", "PUT", "/api/v1/cart/gift-card", '{"code": "{{g1}}"}', auth="k2")
case("apply-gc-blank", "PUT", "/api/v1/cart/gift-card", {"code": ""}, auth="k1")
case("apply-gc-long", "PUT", "/api/v1/cart/gift-card", {"code": "G" * 33}, auth="k1")
case("apply-gc-malformed", "PUT", "/api/v1/cart/gift-card", {"code": "GC-12"}, auth="k1")
case("apply-gc-unknown", "PUT", "/api/v1/cart/gift-card", {"code": "gc-aaaa-aaaa-aaaa"}, auth="k1")
case("apply-gc", "PUT", "/api/v1/cart/gift-card", '{"code": "{{g1}}"}', auth="k1")
case("gc-disable", "POST", "/api/v1/admin/gift-cards/{{g1}}/disable", auth="kadm")
case("gc-disable-again", "POST", "/api/v1/admin/gift-cards/{{g1}}/disable", auth="kadm")
case("gc-disable-malformed", "POST", "/api/v1/admin/gift-cards/x/disable", auth="kadm")
case("cart-with-disabled-gc", "GET", "/api/v1/cart", auth="k1")
case("apply-gc-disabled", "PUT", "/api/v1/cart/gift-card", '{"code": "{{g1}}"}', auth="k1")
case("apply-gc-2", "PUT", "/api/v1/cart/gift-card", '{"code": " {{g2}} "}', auth="k1")
case("gc-get-after", "GET", "/api/v1/admin/gift-cards/{{g1}}", auth="kadm")
case("gc-list-disabled", "GET", "/api/v1/admin/gift-cards?status=DISABLED", auth="kadm")

# Loyalty points.
case("loyalty-none", "GET", "/api/v1/loyalty", auth="k1")
case("loyalty-tx-none", "GET", "/api/v1/loyalty/transactions", auth="k1")
case("apply-points-empty-cart", "PUT", "/api/v1/cart/loyalty-points", {"points": 100}, auth="k2")
case("apply-points-null", "PUT", "/api/v1/cart/loyalty-points", {"points": None}, auth="k1")
case("apply-points-low", "PUT", "/api/v1/cart/loyalty-points", {"points": 50}, auth="k1")
case("apply-points-high", "PUT", "/api/v1/cart/loyalty-points", {"points": 100000001}, auth="k1")
case("apply-points-step", "PUT", "/api/v1/cart/loyalty-points", {"points": 150}, auth="k1")
case("apply-points-insufficient", "PUT", "/api/v1/cart/loyalty-points", {"points": 1000}, auth="k1")
case("loyalty", "GET", "/api/v1/loyalty", auth="k1", sql=[
    "INSERT INTO loyalty_accounts (username, balance, lifetime_earned, created_at, updated_at) "
    "VALUES ('cartuser1', 120000, 1500, now(), now())",
    "INSERT INTO loyalty_transactions (username, type, points, balance_after, order_id, reference, created_at) "
    "VALUES ('cartuser1', 'EARNED', 120000, 120000, NULL, 'parity:1', now())"])
case("loyalty-tx", "GET", "/api/v1/loyalty/transactions?page=0&size=0", auth="k1")
case("loyalty-tx-bad-page", "GET", "/api/v1/loyalty/transactions?page=x", auth="k1")
case("apply-points", "PUT", "/api/v1/cart/loyalty-points", {"points": 1000}, auth="k1")
case("apply-points-capped", "PUT", "/api/v1/cart/loyalty-points", {"points": 100000}, auth="k1")
case("remove-gc", "DELETE", "/api/v1/cart/gift-card", auth="k1")
case("cart-points-only", "GET", "/api/v1/cart", auth="k1")
case("remove-points", "DELETE", "/api/v1/cart/loyalty-points", auth="k1")
case("remove-points-again", "DELETE", "/api/v1/cart/loyalty-points", auth="k1")
case("tender-rows", "GET", "/api/v1/cart", auth="k1", db=(
    "SELECT username, gift_card_code IS NULL, points FROM cart_tenders "
    "WHERE username LIKE 'cartuser%' ORDER BY username"))

# VAT.
case("vat-list", "GET", "/api/v1/vat-rates", auth="k1")
for country in ("PL", "polska", "U.K.", "united-states", "Atlantis", "zz"):
    case(f"vat-get-{country}", "GET", f"/api/v1/vat-rates/{country}", auth="k1")
case("vat-upsert-forbidden", "PUT", "/api/v1/admin/vat-rates/PL", {"countryName": "Poland", "rate": 23}, auth="k1")
case("vat-upsert-empty", "PUT", "/api/v1/admin/vat-rates/PL", {}, auth="kadm")
case("vat-upsert-range", "PUT", "/api/v1/admin/vat-rates/PL", {"countryName": "P" * 65, "rate": 60.123}, auth="kadm")
case("vat-upsert-bad-code", "PUT", "/api/v1/admin/vat-rates/P1", {"countryName": "Poland", "rate": 23}, auth="kadm")
case("vat-upsert-create", "PUT", "/api/v1/admin/vat-rates/zq", {"countryName": " Zedland ", "rate": 7.5}, auth="kadm")
case("vat-upsert-update", "PUT", "/api/v1/admin/vat-rates/ZQ", {"countryName": "Zedland", "rate": 0}, auth="kadm")
case("vat-upsert-alias", "PUT", "/api/v1/admin/vat-rates/uk", {"countryName": "United Kingdom", "rate": 20}, auth="kadm")
case("tax-preview-missing", "GET", "/api/v1/cart/tax-preview", auth="k1")
case("tax-preview-blank", "GET", "/api/v1/cart/tax-preview?country=%20", auth="k1")
case("tax-preview-unknown", "GET", "/api/v1/cart/tax-preview?country=Atlantis", auth="k1")
case("tax-preview", "GET", "/api/v1/cart/tax-preview?country=Poland", auth="k1")
case("tax-preview-zero-rate", "GET", "/api/v1/cart/tax-preview?country=zq", auth="k1")
case("tax-preview-empty-cart", "GET", "/api/v1/cart/tax-preview?country=DE", auth="k2")

# Currencies.
case("currencies", "GET", "/api/v1/currencies", auth="k1")
for name, query in [("default-from", "amount=100&to=EUR"), ("eur-pln", "amount=12.5&from=eur&to=pln"),
                    ("plus", "amount=%2B5.000&to=PLN"), ("zero", "amount=0&to=EUR"),
                    ("missing-amount", "to=EUR"), ("negative", "amount=-1&to=EUR"),
                    ("not-number", "amount=abc&to=EUR"), ("exponent", "amount=1e3&to=EUR"),
                    ("decimals", "amount=1.005&to=EUR"), ("too-big", "amount=100000000&to=EUR"),
                    ("missing-to", "amount=1"), ("empty-from", "amount=1&from=&to=EUR"),
                    ("short-to", "amount=1&to=EU"), ("unknown-from", "amount=1&from=XXX&to=EUR")]:
    case(f"convert-{name}", "GET", f"/api/v1/currencies/convert?{query}", auth="k1")
case("currency-upsert-forbidden", "PUT", "/api/v1/admin/currencies/CHF",
     {"name": "Swiss Franc", "symbol": "CHF", "rateToUsd": 1.1}, auth="k1")
case("currency-upsert-empty", "PUT", "/api/v1/admin/currencies/CHF", {}, auth="kadm")
case("currency-upsert-invalid", "PUT", "/api/v1/admin/currencies/CHF",
     {"name": "N" * 65, "symbol": "SYMBOLTOOLONG", "rateToUsd": 0}, auth="kadm")
case("currency-upsert-digits", "PUT", "/api/v1/admin/currencies/CHF",
     {"name": "Swiss Franc", "symbol": "CHF", "rateToUsd": 1.1234567}, auth="kadm")
case("currency-upsert-bad-code", "PUT", "/api/v1/admin/currencies/CH",
     {"name": "Swiss Franc", "symbol": "CHF", "rateToUsd": 1.1}, auth="kadm")
case("currency-upsert-usd", "PUT", "/api/v1/admin/currencies/usd",
     {"name": "US Dollar", "symbol": "$", "rateToUsd": 2}, auth="kadm")
case("currency-upsert-usd-same", "PUT", "/api/v1/admin/currencies/USD",
     {"name": "US Dollar", "symbol": "$", "rateToUsd": "1.0000001"}, auth="kadm")
case("currency-upsert-create", "PUT", "/api/v1/admin/currencies/zqx",
     {"name": " Zed Crown ", "symbol": " Z ", "rateToUsd": 0.123456}, auth="kadm")
case("currency-upsert-update", "PUT", "/api/v1/admin/currencies/ZQX",
     {"name": "Zed Crown", "symbol": "Z", "rateToUsd": "2"}, auth="kadm")
case("convert-new", "GET", "/api/v1/currencies/convert?amount=10&from=zqx&to=eur", auth="k1")

# Clearing the cart takes the coupon and tenders with it.
case("apply-coupon-before-clear", "PUT", "/api/v1/cart/coupon", {"code": "CART10"}, auth="k1")
case("clear", "DELETE", "/api/v1/cart", auth="k1")
case("after-clear", "GET", "/api/v1/cart", auth="k1", db=(
    "SELECT (SELECT count(*) FROM cart_items WHERE username = 'cartuser1'), "
    "(SELECT count(*) FROM cart_coupons WHERE username = 'cartuser1'), "
    "(SELECT count(*) FROM cart_tenders WHERE username = 'cartuser1')"))

target = os.path.join(os.path.dirname(__file__), "..", "cases", "40-cart.json")
with open(target, "w") as out:
    json.dump(cases, out, indent=1, ensure_ascii=False)
    out.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(target)}")
