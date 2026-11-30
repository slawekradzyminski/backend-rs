#!/usr/bin/env python3
"""Writes scripts/parity/cases/30-catalog.json (slice 4): products and their ETags, search,
inventory through the warehouse ledger (warehouse_mock.py), reviews, the wishlist, CSV import
and export, QR codes and the stock command outbox. Edit this file, not the JSON."""

import json
import os

JSON = {"Content-Type": "application/json"}
cases = []


def case(name, method, path, body=None, auth=None, headers=None, **extra):
    item = {"name": name, "method": method, "path": path,
            "headers": dict(JSON if body is not None else {}, **(headers or {}))}
    if body is not None:
        item["body"] = body if isinstance(body, str) else json.dumps(body)
    if auth:
        item["auth"] = auth
    item.update(extra)
    cases.append(item)


def db(name, query, **extra):
    cases.append({"name": name, "db": query, **extra})


def ledger(name, **extra):
    cases.append({"name": name, "ledger": True, **extra})


def mode(name, value):
    cases.append({"name": name, "ledger_mode": value})


P = "/api/v1/products"
INV = "/api/v1/admin/inventory"
OUTBOX = ("SELECT command, product_id, initial_quantity, actor, status, attempts > 0, last_error, "
          "correlation_request_id IS NOT NULL, traceparent IS NOT NULL, processed_at IS NULL "
          "FROM stock_command_outbox WHERE id > 8 ORDER BY id")
PRODUCTS = ("SELECT id, name, description, price, stock_quantity, category, image_url, version, "
            "stock_ledger_version FROM products ORDER BY id")

# Accounts: the admin and two customers of this file.
case("cat-signin-admin", "POST", "/api/v1/users/signin",
     {"username": "admin", "password": "LocalDemoAdmin123!"}, save={"cadmin": "token"})
for n in (1, 2):
    case(f"cat-signup-{n}", "POST", "/api/v1/users/signup",
         {"username": f"catuser{n}", "email": f"catuser{n}@example.com", "password": f"Catalog-pass-{n}",
          "firstName": "Cata", "lastName": "Logue"})
    case(f"cat-signin-{n}", "POST", "/api/v1/users/signin",
         {"username": f"catuser{n}", "password": f"Catalog-pass-{n}"}, save={f"cu{n}": "token"})
cases.append({"name": "cat-wait-dispatch", "db": "SELECT 1", "wait": 3})
ledger("cat-ledger-seeded-initial-stock")
db("cat-outbox-seeded", "SELECT command, product_id, initial_quantity, actor, status, attempts > 0, last_error "
   "FROM stock_command_outbox ORDER BY id")
db("cat-products-seeded", PRODUCTS)

# Products: reads.
case("prod-list", "GET", P, auth="cu1", unordered=True)
case("prod-list-anonymous", "GET", P)
case("prod-get", "GET", f"{P}/1", auth="cu1")
for name, ident in [("missing", "999999"), ("abc", "abc"), ("hex", "0x1"), ("overflow", "9223372036854775808"),
                    ("negative", "-1"), ("max", "9223372036854775807"), ("space", "%201"), ("decimal", "1.5")]:
    case(f"prod-get-{name}", "GET", f"{P}/{ident}", auth="cu1")
for name, tag in [("match", '"0"'), ("weak", 'W/"0"'), ("star", "*"), ("other", '"1"'), ("list", '"5", "0"'),
                  ("zero-padded", '"00"'), ("junk-around", 'xx"0"y'), ("unquoted", "0"), ("blank", " ")]:
    case(f"prod-get-if-none-match-{name}", "GET", f"{P}/1", auth="cu1", headers={"If-None-Match": tag})
case("prod-get-accept-html", "GET", f"{P}/1", auth="cu1", headers={"Accept": "text/html"})
case("prod-patch", "PATCH", P, auth="cu1")
case("prod-patch-item", "PATCH", f"{P}/1", auth="cu1")
case("prod-options-item", "OPTIONS", f"{P}/1", auth="cu1")

# Products: create.
NEW = {"name": "Parity Lamp", "description": "A lamp for parity", "price": 12.50, "stockQuantity": 7,
       "category": "Home", "imageUrl": "https://example.com/lamp.png"}
case("prod-create", "POST", P, json.dumps(NEW).replace("12.5", "12.50"), auth="cadmin", save={"p1": "id"})
ledger("prod-create-ledger")
db("prod-create-outbox", OUTBOX)
case("prod-create-client", "POST", P, NEW, auth="cu1")
case("prod-create-anonymous", "POST", P, NEW)
case("prod-create-invalid-course", "POST", P,
     {"name": "ab", "description": "", "price": 0, "stockQuantity": -1, "category": "", "imageUrl": "invalid-url"},
     auth="cadmin")
case("prod-create-empty", "POST", P, {}, auth="cadmin")
case("prod-create-nulls", "POST", P, {k: None for k in NEW}, auth="cadmin")
for name, override in [("stock-float", {"stockQuantity": 1.5}), ("stock-string", {"stockQuantity": "3"}),
                       ("stock-big", "99999999999"), ("price-string", {"price": "12.50"}),
                       ("price-word", {"price": "abc"}), ("price-exp", "1e1"), ("price-bool", {"price": True}),
                       ("price-too-precise", {"price": 0.001}), ("price-too-big", {"price": 123456789}),
                       ("price-three-decimals", "12.500"), ("name-number", {"name": 5}),
                       ("url-ftp", {"imageUrl": "ftp://x.com/a.png"}), ("url-relative", {"imageUrl": "/images/a.png"}),
                       ("url-empty", {"imageUrl": ""}), ("url-space", {"imageUrl": "http://exa mple.com"}),
                       ("url-underscore-host", {"imageUrl": "http://my_host/x.png"}),
                       ("long-name", {"name": "x" * 101}), ("blank-name", {"name": "   "})]:
    body = dict(NEW, name=f"Variant {name}")
    if isinstance(override, dict):
        body.update(override)
        text = json.dumps(body)
    elif name == "stock-big":
        text = json.dumps(body).replace('"stockQuantity": 7', '"stockQuantity": 99999999999')
    else:
        text = json.dumps(body).replace('"price": 12.5', f'"price": {override}')
    case(f"prod-create-{name}", "POST", P, text, auth="cadmin")
case("prod-create-malformed", "POST", P, "{bad", auth="cadmin")
case("prod-create-text-plain", "POST", P, json.dumps(NEW), auth="cadmin", headers={"Content-Type": "text/plain"})
ledger("prod-create-variants-ledger")
db("prod-create-products", PRODUCTS)

# Products: update and ETags.
case("prod-get-new", "GET", f"{P}/{{{{p1}}}}", auth="cu1")
case("prod-put-price", "PUT", f"{P}/{{{{p1}}}}", {"price": 10}, auth="cadmin")
case("prod-put-same-price", "PUT", f"{P}/{{{{p1}}}}", {"price": 10.00}, auth="cadmin")
case("prod-put-empty", "PUT", f"{P}/{{{{p1}}}}", {}, auth="cadmin")
case("prod-put-if-match", "PUT", f"{P}/{{{{p1}}}}", {"name": "Parity Lamp II"}, auth="cadmin",
     headers={"If-Match": '"1"'})
case("prod-put-if-match-stale", "PUT", f"{P}/{{{{p1}}}}", {"name": "Stale"}, auth="cadmin",
     headers={"If-Match": '"1"'})
case("prod-put-if-match-weak", "PUT", f"{P}/{{{{p1}}}}", {"description": "Weak tag"}, auth="cadmin",
     headers={"If-Match": 'W/"2"'})
case("prod-put-if-match-star", "PUT", f"{P}/{{{{p1}}}}", {"category": "Lighting"}, auth="cadmin",
     headers={"If-Match": "*"})
case("prod-put-if-match-bad", "PUT", f"{P}/{{{{p1}}}}", {"category": "Bad"}, auth="cadmin",
     headers={"If-Match": "4"})
case("prod-put-if-match-invalid-body", "PUT", f"{P}/{{{{p1}}}}", {"price": -1}, auth="cadmin",
     headers={"If-Match": "nope"})
case("prod-put-empty-strings", "PUT", f"{P}/{{{{p1}}}}", {"description": "", "category": "", "imageUrl": ""},
     auth="cadmin")
case("prod-put-invalid-course", "PUT", f"{P}/{{{{p1}}}}",
     {"name": "ab", "description": "", "price": 0, "stockQuantity": -1, "category": "", "imageUrl": "invalid-url"},
     auth="cadmin")
case("prod-put-blank-category", "PUT", f"{P}/{{{{p1}}}}", {"category": "  "}, auth="cadmin")
case("prod-put-stock", "PUT", f"{P}/{{{{p1}}}}", {"stockQuantity": 11, "name": "Parity Lamp III"}, auth="cadmin")
ledger("prod-put-stock-ledger")
case("prod-put-stock-stale-if-match", "PUT", f"{P}/{{{{p1}}}}", {"stockQuantity": 12}, auth="cadmin",
     headers={"If-Match": '"0"'})
case("prod-get-after-updates", "GET", f"{P}/{{{{p1}}}}", auth="cu1")
case("prod-put-missing", "PUT", f"{P}/999999", {"price": 5}, auth="cadmin")
case("prod-put-missing-stock", "PUT", f"{P}/999999", {"stockQuantity": 5}, auth="cadmin")
case("prod-put-search", "PUT", f"{P}/search", {"price": 5}, auth="cadmin")
case("prod-put-client", "PUT", f"{P}/{{{{p1}}}}", {"price": 5}, auth="cu1")
case("prod-put-no-body", "PUT", f"{P}/{{{{p1}}}}", auth="cadmin")
mode("prod-ledger-down", "error")
case("prod-put-stock-ledger-down", "PUT", f"{P}/{{{{p1}}}}", {"stockQuantity": 1, "price": 99}, auth="cadmin")
case("prod-create-ledger-down", "POST", P, dict(NEW, name="Created while down"), auth="cadmin", save={"pdown": "id"})
mode("prod-ledger-up", "ok")
ledger("prod-ledger-down-calls")
db("prod-update-products", PRODUCTS)
db("prod-update-outbox", OUTBOX)

# Search.
S = f"{P}/search"
for name, query in [("default", ""), ("q", "q=iphone"), ("q-accents", "q=%C5%BC%C3%B3%C5%82w"), ("q-like-chars", "q=%25_"),
                    ("category", "category=Electronics"), ("categories", "category=electronics,home&category=Beauty"),
                    ("price-range", "minPrice=10&maxPrice=500.5"), ("in-stock", "inStock=TRUE"),
                    ("in-stock-false", "inStock=false"), ("page", "page=1&size=3"), ("size", "size=100"),
                    ("sort-price-asc", "sort=price_asc"), ("sort-price-desc", "sort=PRICE_DESC"),
                    ("sort-name", "sort=name_asc"), ("sort-rating", "sort=rating_desc"),
                    ("sort-relevance-q", "q=e&sort=relevance"), ("sort-newest", "sort=newest"),
                    ("min-rating", "minRating=1"), ("no-match", "q=zzzzzz"), ("blank-values", "q=%20&minPrice=&page=")]:
    case(f"search-{name}", "GET", f"{S}?{query}" if query else S, auth="cu1")
for name, query in [("number", "minPrice=x"), ("two", "minPrice=x&maxPrice=y"), ("inverted", "minPrice=5&maxPrice=1"),
                    ("negative", "minPrice=-1&maxPrice=-2"), ("rating", "minRating=6"), ("in-stock", "inStock=yes"),
                    ("page", "page=-1"), ("size", "size=0"), ("size-word", "size=x"), ("sort", "sort=popular"),
                    ("q-long", "q=" + "a" * 101), ("categories", "category=" + ",".join(str(i) for i in range(21))),
                    ("all", "minPrice=x&maxPrice=y&minRating=z&inStock=q&page=a&size=b&sort=w")]:
    case(f"search-error-{name}", "GET", f"{S}?{query}", auth="cu1")
case("search-anonymous", "GET", S)

# Inventory.
case("inv-create-product", "POST", P, dict(NEW, name="Inventory Probe", category="InvCat", stockQuantity=5),
     auth="cadmin", save={"p2": "id"})
for name, query in [("default", ""), ("search", "search=INVENTORY%20probe&category=INVCAT&status=LOW_STOCK"),
                    ("out", "status=OUT_OF_STOCK"), ("in", "status=IN_STOCK&lowStockThreshold=100"),
                    ("page", "page=-3&size=500"), ("size-zero", "size=0"), ("status-space", "status=%20LOW_STOCK"),
                    ("like-wildcards", "search=%25")]:
    case(f"inv-list-{name}", "GET", f"{INV}?{query}" if query else INV, auth="cadmin")
for name, query in [("threshold", "lowStockThreshold=0"), ("status", "status=bogus"), ("page", "page=abc"),
                    ("size", "size=1.5"), ("threshold-word", "lowStockThreshold=x")]:
    case(f"inv-list-error-{name}", "GET", f"{INV}?{query}", auth="cadmin")
case("inv-list-client", "GET", INV, auth="cu1")
case("inv-item", "GET", f"{INV}/{{{{p2}}}}", auth="cadmin")
case("inv-item-threshold", "GET", f"{INV}/{{{{p2}}}}?lowStockThreshold=4", auth="cadmin")
case("inv-item-threshold-zero", "GET", f"{INV}/999999?lowStockThreshold=0", auth="cadmin")
case("inv-item-missing", "GET", f"{INV}/999999", auth="cadmin")
case("inv-item-minus-one", "GET", f"{INV}/-1", auth="cadmin")
case("inv-item-abc", "GET", f"{INV}/abc", auth="cadmin")
ADJ = f"{INV}/{{{{p2}}}}/adjustments"
RID = "6f1c3f0e-1111-4222-8333-444455556666"
case("inv-adjust", "POST", ADJ, {"delta": 3, "reason": "Recount", "requestId": RID}, auth="cadmin")
case("inv-adjust-replay", "POST", ADJ, {"delta": 3, "reason": "Recount", "requestId": RID}, auth="cadmin")
case("inv-adjust-replay-different", "POST", ADJ, {"delta": 4, "reason": "Recount", "requestId": RID}, auth="cadmin")
case("inv-adjust-insufficient", "POST", ADJ,
     {"delta": -100, "reason": "Too much", "requestId": "6f1c3f0e-1111-4222-8333-444455556667"}, auth="cadmin")
case("inv-adjust-zero", "POST", ADJ, {"delta": 0, "reason": "", "requestId": None}, auth="cadmin")
case("inv-adjust-empty", "POST", ADJ, {}, auth="cadmin")
case("inv-adjust-bad-uuid", "POST", ADJ, {"delta": 1, "reason": "r", "requestId": "x"}, auth="cadmin")
case("inv-adjust-base64-uuid", "POST", ADJ, {"delta": 1, "reason": "b64", "requestId": "bxw/DhERQiKDM0REVVVmZg=="},
     auth="cadmin")
case("inv-adjust-string-delta", "POST", ADJ, {"delta": "1", "reason": "r", "requestId": RID}, auth="cadmin")
case("inv-adjust-long-reason", "POST", ADJ, {"delta": 1, "reason": "r" * 501, "requestId": RID}, auth="cadmin")
case("inv-adjust-missing", "POST", f"{INV}/999999/adjustments",
     {"delta": 1, "reason": "r", "requestId": RID}, auth="cadmin")
case("inv-adjust-abc", "POST", f"{INV}/abc/adjustments", {"delta": 1, "reason": "r", "requestId": RID}, auth="cadmin")
for ledger_mode, status in [("error", "500"), ("garbage", "garbage"), ("conflict", "409"), ("unauthorized", "401")]:
    mode(f"inv-ledger-{status}-on", ledger_mode)
    case(f"inv-adjust-ledger-{status}", "POST", ADJ,
         {"delta": 1, "reason": "Fails", "requestId": "6f1c3f0e-1111-4222-8333-44445555666a"}, auth="cadmin")
    case(f"inv-movements-ledger-{status}", "GET", f"{INV}/{{{{p2}}}}/movements", auth="cadmin")
    mode(f"inv-ledger-{status}-off", "ok")
case("inv-movements", "GET", f"{INV}/{{{{p2}}}}/movements", auth="cadmin")
case("inv-movements-page", "GET", f"{INV}/{{{{p2}}}}/movements?page=1&size=1", auth="cadmin")
case("inv-movements-clamp", "GET", f"{INV}/{{{{p2}}}}/movements?page=-1&size=1000", auth="cadmin")
case("inv-movements-no-item", "GET", f"{INV}/{{{{pdown}}}}/movements", auth="cadmin")
case("inv-movements-missing", "GET", f"{INV}/999999/movements", auth="cadmin")
case("inv-item-after", "GET", f"{INV}/{{{{p2}}}}", auth="cadmin")
case("inv-patch", "PATCH", f"{INV}/1", auth="cadmin")
ledger("inv-ledger-calls")
db("inv-products", PRODUCTS)

# Reviews: catuser1 received p2 (a delivered order).
R = f"{P}/{{{{p2}}}}/reviews"
cases.append({"name": "rev-delivered-order", "db": "SELECT 1", "sql": [
    "INSERT INTO orders (created_at, status, total_amount, updated_at, username) "
    "VALUES (now(), 'DELIVERED', 10, now(), 'catuser1')",
    "INSERT INTO order_items (price, quantity, order_id, product_id) "
    "SELECT 10, 1, max(id), {{p2}} FROM orders WHERE username = 'catuser1'"]})
case("rev-list-empty", "GET", R, auth="cu1")
case("rev-list-missing-product", "GET", f"{P}/999999/reviews", auth="cu1")
case("rev-summary-empty", "GET", f"{R}/summary", auth="cu1")
case("rev-mine-eligible", "GET", f"{R}/mine", auth="cu1")
case("rev-mine-not-eligible", "GET", f"{R}/mine", auth="cu2")
case("rev-mine-missing-product", "GET", f"{P}/999999/reviews/mine", auth="cu1")
REVIEW = {"rating": 4, "title": "  Bright lamp  ", "body": "  Works well in the evening.  "}
case("rev-create-not-eligible", "POST", R, REVIEW, auth="cu2")
case("rev-create-invalid", "POST", R, {"rating": 9, "title": "ab", "body": "short"}, auth="cu1")
case("rev-create-empty", "POST", R, {}, auth="cu1")
case("rev-create-blank", "POST", R, {"rating": 0, "title": "   ", "body": " "}, auth="cu1")
case("rev-create-string-rating", "POST", R, {"rating": "4", "title": "abc", "body": "0123456789"}, auth="cu1")
case("rev-create-missing-product", "POST", f"{P}/999999/reviews", REVIEW, auth="cu1")
case("rev-create", "POST", R, REVIEW, auth="cu1", save={"rev": "id"})
case("rev-create-again", "POST", R, REVIEW, auth="cu1")
case("rev-mine-existing", "GET", f"{R}/mine", auth="cu1")
case("rev-queue", "GET", "/api/v1/admin/reviews?status=PENDING", auth="cadmin")
case("rev-queue-all", "GET", "/api/v1/admin/reviews?page=-1&size=0", auth="cadmin")
case("rev-queue-bad-status", "GET", "/api/v1/admin/reviews?status=pending", auth="cadmin")
case("rev-queue-client", "GET", "/api/v1/admin/reviews", auth="cu1")
M = "/api/v1/admin/reviews/{{rev}}/moderation"
case("rev-moderate-reject-no-note", "PUT", M, {"decision": "REJECTED", "note": "  "}, auth="cadmin")
case("rev-moderate-reject", "PUT", M, {"decision": "REJECTED", "note": "  Mentions a shop  "}, auth="cadmin")
case("rev-moderate-invalid", "PUT", M, {"decision": "approved", "note": "x" * 501}, auth="cadmin")
case("rev-moderate-empty", "PUT", M, {}, auth="cadmin")
case("rev-moderate-ordinal", "PUT", "/api/v1/admin/reviews/999999/moderation", {"decision": 0}, auth="cadmin")
case("rev-moderate-missing", "PUT", "/api/v1/admin/reviews/999999/moderation", {"decision": "APPROVED"},
     auth="cadmin")
case("rev-moderate-approve", "PUT", M, {"decision": "APPROVED"}, auth="cadmin")
case("rev-moderate-approve-again", "PUT", M, {"decision": "APPROVED"}, auth="cadmin")
case("rev-list-approved", "GET", R, auth="cu2")
case("rev-summary", "GET", f"{R}/summary", auth="cu2")
case("rev-search-rating", "GET", f"{S}?minRating=4&sort=rating_desc", auth="cu1")
case("rev-update-mine", "PUT", f"{R}/mine", {"rating": 5, "title": "Great lamp", "body": "Even better than before."},
     auth="cu1")
case("rev-update-not-mine", "PUT", f"{R}/mine", REVIEW, auth="cu2")
case("rev-delete-not-mine", "DELETE", f"{R}/mine", auth="cu2")
db("rev-rows", "SELECT product_id, username, rating, title, body, status, moderation_note, moderated_by, "
   "created_at <= updated_at FROM product_reviews ORDER BY id")
case("rev-delete-mine", "DELETE", f"{R}/mine", auth="cu1")
case("rev-delete-mine-again", "DELETE", f"{R}/mine", auth="cu1")
case("rev-patch", "PATCH", f"{R}/mine", auth="cu1")

# Wishlist.
W = "/api/v1/wishlist"
case("wish-list-empty", "GET", W, auth="cu1")
case("wish-put-no-body", "PUT", f"{W}/{{{{p2}}}}", auth="cu1")
case("wish-put-update", "PUT", f"{W}/{{{{p2}}}}", {"notifyWhenAvailable": True}, auth="cu1")
case("wish-put-null-body", "PUT", f"{W}/{{{{p2}}}}", "null", auth="cu1")
case("wish-put-string-flag", "PUT", f"{W}/1", {"notifyWhenAvailable": "true"}, auth="cu1")
case("wish-put-int-flag", "PUT", f"{W}/1", {"notifyWhenAvailable": 0}, auth="cu1")
case("wish-put-bad-flag", "PUT", f"{W}/1", {"notifyWhenAvailable": "yes"}, auth="cu1")
case("wish-put-array", "PUT", f"{W}/1", "[]", auth="cu1")
case("wish-put-missing", "PUT", f"{W}/999999", auth="cu1")
case("wish-put-abc", "PUT", f"{W}/abc", auth="cu1")
case("wish-list", "GET", W, auth="cu1")
case("wish-delete", "DELETE", f"{W}/{{{{p2}}}}", auth="cu1")
case("wish-delete-again", "DELETE", f"{W}/{{{{p2}}}}", auth="cu1")
case("wish-anonymous", "GET", W)
case("wish-patch", "PATCH", f"{W}/1", auth="cu1")

# Product delete: referenced (order item), then a free one.
case("prod-delete-referenced", "DELETE", f"{P}/{{{{p2}}}}", auth="cadmin")
case("prod-delete", "DELETE", f"{P}/{{{{pdown}}}}", auth="cadmin")
case("prod-delete-again", "DELETE", f"{P}/{{{{pdown}}}}", auth="cadmin")
case("prod-delete-abc", "DELETE", f"{P}/abc", auth="cadmin")
case("prod-delete-client", "DELETE", f"{P}/1", auth="cu1")
cases.append({"name": "prod-delete-wait", "db": "SELECT 1", "wait": 2})
ledger("prod-delete-ledger")
db("prod-delete-outbox", OUTBOX)

# CSV export and import.
B = "XparityBoundary"


def multipart(content, name="file"):
    return (f"--{B}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"products.csv\"\r\n"
            f"Content-Type: text/csv\r\n\r\n{content}\r\n--{B}--\r\n")


MP = {"Content-Type": f"multipart/form-data; boundary={B}"}
IMPORT = "/api/v1/admin/products/import"
HEADER = "name,description,price,stockQuantity,category,imageUrl\r\n"
case("csv-export", "GET", "/api/v1/admin/products/export", auth="cadmin", exact=True)
case("csv-export-json", "GET", "/api/v1/admin/products/export", auth="cadmin", headers={"Accept": "application/json"})
case("csv-export-client", "GET", "/api/v1/admin/products/export", auth="cu1")
for name, content, query in [
        ("dry-run", HEADER + "CSV Kettle,Boils water,19.99,4,Kitchen,\r\n", "?dryRun=true"),
        ("errors", "id,name,description,price,stockQuantity,category,imageUrl\r\n"
                   "999999,X,,abc,-1,,ftp://x\r\n,Ok name,Desc,1.5,x,Cat,\r\nzz,Name,D,1,1,C,\r\n"
                   "1,a,b,1,1,c\r\n", ""),
        ("header-errors", "name,Name,bogus,price\r\n", ""),
        ("malformed", HEADER + "\"unterminated,x\r\n", ""),
        ("malformed-quote", HEADER + "a\"b,c,1,1,d,\r\n", ""),
        ("empty-rows", HEADER + ",,,,,\r\n\r\n", ""),
        ("create", HEADER + "CSV Kettle,\"Boils, water\",19.99,4,Kitchen,https://example.com/k.png\r\n"
                            "CSV Toaster,Toasts,25,0,Kitchen,\r\n", ""),
        ("bad-dry-run", HEADER, "?dryRun=maybe")]:
    case(f"csv-import-{name}", "POST", IMPORT + query, multipart(content), auth="cadmin", headers=MP,
         sort_errors=True)
ledger("csv-create-ledger")
case("csv-import-update", "POST", IMPORT,
     multipart("id,name,description,price,stockQuantity,category,imageUrl\r\n"
               "{{p1}},Parity Lamp IV,Lamp,10,15,Lighting,\r\n"), auth="cadmin", headers=MP, sort_errors=True)
case("csv-import-unchanged", "POST", IMPORT,
     multipart("id,name,description,price,stockQuantity,category,imageUrl\r\n"
               "{{p1}},Parity Lamp IV,Lamp,10.00,15,Lighting,\r\n"), auth="cadmin", headers=MP, sort_errors=True)
ledger("csv-update-ledger")
case("csv-import-empty-file", "POST", IMPORT, multipart(""), auth="cadmin", headers=MP)
case("csv-import-no-file-part", "POST", IMPORT, multipart("x", name="other"), auth="cadmin", headers=MP)
case("csv-import-json", "POST", IMPORT, {"file": "x"}, auth="cadmin")
case("csv-import-client", "POST", IMPORT, multipart(HEADER), auth="cu1", headers=MP)
db("csv-products", PRODUCTS)

# QR codes.
Q = "/api/v1/qr/create"
PNG = {"Accept": "image/png"}
case("qr-png", "POST", Q, {"text": "https://awesome-testing.com"}, auth="cu1", headers=PNG, exact=True)
case("qr-png-utf8", "POST", Q, {"text": "Zażółć gęślą jaźń 😀"}, auth="cu1", headers=PNG, exact=True)
case("qr-no-accept", "POST", Q, {"text": "abc"}, auth="cu1", exact=True)
case("qr-accept-json", "POST", Q, {"text": "abc"}, auth="cu1", headers={"Accept": "application/json"})
case("qr-accept-json-invalid", "POST", Q, {"text": ""}, auth="cu1", headers={"Accept": "application/json"})
case("qr-accept-html", "POST", Q, {"text": "abc"}, auth="cu1", headers={"Accept": "text/html"})
case("qr-accept-html-invalid", "POST", Q, {"text": ""}, auth="cu1", headers={"Accept": "text/html"})
case("qr-blank", "POST", Q, {"text": "   "}, auth="cu1", headers=PNG)
case("qr-missing", "POST", Q, {}, auth="cu1", headers=PNG)
case("qr-too-long", "POST", Q, {"text": "x" * 3000}, auth="cu1", headers=PNG)
case("qr-number", "POST", Q, {"text": 5}, auth="cu1", headers=PNG)
case("qr-text-plain", "POST", Q, "abc", auth="cu1", headers={"Content-Type": "text/plain", "Accept": "image/png"})
case("qr-anonymous", "POST", Q, {"text": "abc"}, headers=PNG)
case("qr-get", "GET", Q, auth="cu1")

# warehouse-service's internal inventory API (the ledger import and level pushes).
WT = {"X-Service-Token": "local-warehouse-token"}
for name, query in [("default", ""), ("page", "?afterProductId=3&limit=2"), ("limit-zero", "?limit=0"),
                    ("limit-big", "?limit=501"), ("negative", "?afterProductId=-1"), ("word", "?limit=x"),
                    ("after-word", "?afterProductId=x")]:
    case(f"internal-export-{name}", "GET", f"/internal/v1/inventory/export{query}", headers=WT)
case("internal-export-no-token", "GET", "/internal/v1/inventory/export")
LV = "/internal/v1/inventory/levels"
case("internal-levels", "POST", LV, {"levels": [{"productId": 2, "quantity": 0, "ledgerVersion": 50},
                                               {"productId": 2, "quantity": 7, "ledgerVersion": 40},
                                               {"productId": 999999, "quantity": 1, "ledgerVersion": 1}]}, headers=WT)
case("internal-levels-stale", "POST", LV, {"levels": [{"productId": 2, "quantity": 3, "ledgerVersion": 50}]}, headers=WT)
case("internal-levels-invalid", "POST", LV, {"levels": [{"productId": 0, "quantity": -1}, None]}, headers=WT)
case("internal-levels-null", "POST", LV, {"levels": None}, headers=WT)
case("internal-levels-type", "POST", LV, {"levels": [{"productId": "x"}]}, headers=WT)
case("internal-levels-not-array", "POST", LV, {"levels": 5}, headers=WT)
db("internal-levels-products", PRODUCTS)

with open(os.path.join(os.path.dirname(__file__), "..", "cases", "30-catalog.json"), "w") as handle:
    json.dump(cases, handle, indent=1, ensure_ascii=False)
    handle.write("\n")
print(f"{len(cases)} cases")
