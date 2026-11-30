#!/usr/bin/env python3
"""Writes scripts/parity/cases/90-graphql.json: POST /api/v1/graphql (slice 11): the transport
(limits, batching, media types, malformed bodies), parse, validation and limit errors, every
query and mutation with their access rules and failures, and the traffic summary row."""

import json
import os

ADDRESS = {"street": "Main 1", "city": "Warsaw", "state": "Mazowieckie", "zipCode": "00-001",
           "country": "Poland"}
SESSION = "6f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f"
cases = []


def case(name, method, path, body=None, auth=None, headers=None, **extra):
    entry = {"name": f"gql-{name}", "method": method, "path": path, "profiles": ["local"]}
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


def gql(name, query, variables=None, auth="gu1", operation=None, accept=None, headers=None, **extra):
    body = {"query": query}
    if variables is not None:
        body["variables"] = variables
    if operation is not None:
        body["operationName"] = operation
    sent = dict(headers or {})
    if accept:
        sent["Accept"] = accept
    case(name, "POST", "/api/v1/graphql", body, auth=auth, headers=sent, **extra)


case("signin-admin", "POST", "/api/v1/users/signin",
     {"username": "admin", "password": "LocalDemoAdmin123!"}, save={"gadm": "token"})
for n in (1, 2):
    case(f"signup-{n}", "POST", "/api/v1/users/signup",
         {"username": f"gqluser{n}", "email": f"gqluser{n}@example.com", "password": f"Graph-pass-{n}",
          "firstName": "Gral", "lastName": "Querier"})
    case(f"signin-{n}", "POST", "/api/v1/users/signin",
         {"username": f"gqluser{n}", "password": f"Graph-pass-{n}"}, save={f"gu{n}": "token"})

# Transport.
gql("cart-default-accept", "{ cart { username totalItems totalPrice items { quantity } } }")
gql("cart-json", "{ cart { username } }", accept="application/json")
gql("cart-graphql-response", "{ cart { username } }", accept="application/graphql-response+json")
gql("cart-accept-both", "{ cart { username } }", accept="application/json, application/graphql-response+json")
gql("cart-accept-any", "{ cart { username } }", accept="*/*")
gql("cart-accept-xml", "{ cart { username } }", accept="application/xml")
case("no-token", "POST", "/api/v1/graphql", {"query": "{ cart { username } }"})
case("bad-token", "POST", "/api/v1/graphql", {"query": "{ cart { username } }"},
     headers={"Authorization": "Bearer not-a-valid-jwt"})
case("get", "GET", "/api/v1/graphql?query=%7Bcart%7Busername%7D%7D", auth="gu1")
case("put", "PUT", "/api/v1/graphql", {"query": "{ cart { username } }"}, auth="gu1")
case("malformed-json", "POST", "/api/v1/graphql", '{"query":', auth="gu1")
case("malformed-json-gql", "POST", "/api/v1/graphql", '{"query":', auth="gu1",
     headers={"Accept": "application/graphql-response+json"})
case("empty-body", "POST", "/api/v1/graphql", "", auth="gu1")
case("no-query", "POST", "/api/v1/graphql", {"variables": {}}, auth="gu1")
case("query-number", "POST", "/api/v1/graphql", {"query": 5}, auth="gu1")
case("variables-list", "POST", "/api/v1/graphql", {"query": "{ cart { username } }", "variables": [1]}, auth="gu1")
case("text-plain", "POST", "/api/v1/graphql", '{"query":"{ cart { username } }"}', auth="gu1",
     headers={"Content-Type": "text/plain"})
case("application-graphql", "POST", "/api/v1/graphql", "{ cart { username } }", auth="gu1",
     headers={"Content-Type": "application/graphql"})
case("batch", "POST", "/api/v1/graphql", '  [{"query":"{ cart { username } }"}]', auth="gu1")
case("batch-no-token", "POST", "/api/v1/graphql", '[{"query":"{ cart { username } }"}]')
case("too-large", "POST", "/api/v1/graphql",
     json.dumps({"query": "{ cart { username } }", "variables": {"pad": "x" * 70000}}), auth="gu1")
case("too-large-no-token", "POST", "/api/v1/graphql", "x" * 65537)
case("exactly-limit", "POST", "/api/v1/graphql",
     json.dumps({"query": "{ cart { username } }", "variables": {"pad": "x" * (65536 - 58)}}), auth="gu1")
case("graphiql", "GET", "/api/v1/graphiql")
case("graphiql-path", "GET", "/api/v1/graphiql?path=/api/v1/graphql")
case("graphiql-post", "POST", "/api/v1/graphiql", "{}")

# Request errors.
for accept in ("application/json", "application/graphql-response+json"):
    tag = "json" if accept == "application/json" else "gql"
    gql(f"syntax-{tag}", "query InvalidSyntax {", {}, accept=accept)
    gql(f"unknown-field-{tag}", "query UnknownField { unknownField }", {}, accept=accept)
    gql(f"required-variable-{tag}", "query RequiredVariable($id: ID!) { product(id: $id) { id } }", {},
        accept=accept)
    gql(f"wrong-variable-{tag}", "query WrongVariable($limit: Int!) { products(limit: $limit) { total } }",
        {"limit": "bad"}, accept=accept)
gql("syntax-garbage", "}}}")
gql("syntax-empty", "")
gql("syntax-unterminated-string", '{ product(id: "1) { id } }')
gql("missing-argument", "{ product { id } }")
gql("unknown-argument", "{ cart(owner: \"x\") { username } }")
gql("wrong-argument-type", "{ products(limit: \"x\") { total } }")
gql("enum-unknown", "{ orders(status: SOLD) { total } }")
gql("scalar-selection", "{ cart { username { x } } }")
gql("object-without-selection", "{ cart }")
gql("unused-variable", "query Q($x: Int) { cart { username } }")
gql("undefined-variable", "{ products(limit: $x) { total } }")
gql("unknown-fragment", "{ ...Missing }")
gql("duplicate-operation", "query A { cart { username } } query A { cart { username } }", operation="A")
gql("subscription", "subscription { cart { username } }")
multi = "query Own { cart { username totalItems } } query Denied { inventory { total } }"
gql("multi-own", multi, {}, operation="Own")
gql("multi-denied", multi, {}, operation="Denied")
gql("multi-missing", multi, {})
gql("multi-unknown", multi, {}, operation="Absent")
gql("single-wrong-name", "query Own { cart { username } }", operation="Other")
gql("anonymous-with-name", "{ cart { username } }", operation="Other")
gql("typename", "{ __typename }")
gql("root-fields-query", "query RootFields($typeName: String!) { __type(name: $typeName) { name fields { name } } }",
    {"typeName": "Query"})
gql("root-fields-mutation", "query RootFields($typeName: String!) { __type(name: $typeName) { name fields { name } } }",
    {"typeName": "Mutation"})
gql("type-product", '{ __type(name: "Product") { name kind description fields { name description type { name kind ofType { name kind } } } } }')
gql("type-order-status", '{ __type(name: "OrderStatus") { name kind enumValues { name } } }')
gql("type-update-input", '{ __type(name: "ProductUpdateInput") { name kind description inputFields { name defaultValue type { name kind ofType { name } } } } }')
gql("schema-roots", "{ __schema { queryType { name } mutationType { name } subscriptionType { name } directives { name } } }")
gql("schema-query-args", '{ __type(name: "Query") { fields { name description args { name defaultValue type { name kind ofType { name kind } } } type { name kind } } } }')
gql("schema-description", "{ __schema { description } }")
gql("schema-all-types", "{ __schema { types { name kind description fields { name description isDeprecated args { name description defaultValue } } inputFields { name description defaultValue } enumValues { name description } interfaces { name } possibleTypes { name } ofType { name } } } }")
gql("type-query-description", '{ __type(name: "Query") { description } }')
REF = "kind name ofType { kind name ofType { kind name ofType { kind name } } }"
gql("introspection-full", "{ __schema { description queryType { name } mutationType { name } subscriptionType { name } "
    "types { kind name description specifiedByURL fields(includeDeprecated: true) { name description isDeprecated "
    "deprecationReason args { name description defaultValue type { " + REF + " } } type { " + REF + " } } "
    "inputFields { name description defaultValue type { " + REF + " } } interfaces { name } "
    "enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason } possibleTypes { name } } "
    "directives { name description locations isRepeatable args { name description defaultValue type { " + REF + " } } } } }")
gql("introspection-fragments", "query I { __schema { ...S } t: __type(name: $n) { __typename name fields { type { name fields { name } } } } } "
    "fragment S on __Schema { types { name } }".replace("$n", '"Cart"'))
gql("introspection-two-types", '{ a: __type(name: "Cart") { name } b: __type(name: "Order") { name } }')
gql("introspection-two-schemas", "{ a: __schema { queryType { name } } b: __schema { mutationType { name } } }")
gql("introspection-merged", "{ __schema { types { name } } __schema { queryType { name } } }")
gql("introspection-deprecated", '{ __type(name: "__Type") { fields(includeDeprecated: true) { name isDeprecated } } }')
gql("introspection-variable", "query I($n: String!) { __type(name: $n) { name } }", {"n": "Float"})
gql("introspection-mixed", "{ cart { username __typename } __typename __type(name: \"ID\") { description } }")

# Limits.
deep = "{ cart { items { product { id } } } }"
nested = "{ __schema { types { fields { type { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { ofType { name } } } } } } } } } } } } } } } } } } }"
gql("depth-ok", deep)
gql("depth-exceeded", nested)
gql("depth-exceeded-gql", nested, accept="application/graphql-response+json")
gql("complexity-exceeded", "{ products(limit: 100) { items { id name description price stockQuantity category imageUrl } } "
    "carts(size: 100) { items { username } } }", auth="gadm")
gql("complexity-ok", "{ products(limit: 100) { items { id name } } }")
gql("complexity-variable", "query P($n: Int! = 100) { a: products(limit: $n) { items { id name price category } } "
    "b: products(limit: $n) { items { id name price category } } c: products(limit: $n) { items { id } } }")
gql("complexity-variable-given", "query P($n: Int! = 100) { a: products(limit: $n) { items { id name price category } } "
    "b: products(limit: $n) { items { id name price category } } c: products(limit: $n) { items { id } } }",
    {"n": 5})
gql("complexity-fragments", "{ products(limit: 50) { ...F ...F } } fragment F on ProductPage { items { id name price category imageUrl description stockQuantity } total offset limit }")
gql("depth-and-complexity", "{ products(limit: 100) { items { id name price category imageUrl description stockQuantity } } " + nested[1:])

# Catalog queries.
gql("products-first", "{ products(offset: 0, limit: 3) { total offset limit items { id name description price stockQuantity category imageUrl } } }",
    save={"gp1": "data.products.items.0.id", "gp2": "data.products.items.1.id"})
gql("products-defaults", "{ products { total offset limit items { id price } } }")
gql("products-category", '{ products(category: "ELECTRONICS", limit: 5) { total items { id category } } }')
gql("products-category-blank", '{ products(category: "  ", limit: 2) { total } }')
gql("products-in-stock", "{ products(inStockOnly: true, limit: 2) { total items { stockQuantity } } }")
gql("products-in-stock-false", "{ products(inStockOnly: false, limit: 2) { total } }")
gql("products-offset", "{ products(offset: 7, limit: 4) { total offset items { id } } }")
gql("products-negative-offset", "{ products(offset: -1) { total } }")
gql("products-limit-zero", "{ products(limit: 0) { total } }")
gql("products-limit-101", "{ products(limit: 101) { total } }")
gql("products-limit-huge", "{ products(limit: 3000000000) { total } }")
gql("products-only-total", "{ products { total } }")
gql("product", "query P($id: ID!) { product(id: $id) { id name price stockQuantity } }", {"id": "{{gp1}}"})
gql("product-number-id", "{ product(id: 1) { id } }")
gql("product-missing", '{ product(id: "999999") { id } }')
gql("product-bad-id", '{ product(id: "abc") { id } }')
gql("product-space-id", '{ product(id: " 1 ") { id } }')
gql("product-negative-id", '{ product(id: "-1") { id } }')
gql("product-and-missing", 'query P($id: ID!) { ok: product(id: $id) { id } bad: product(id: "999999") { id } }',
    {"id": "{{gp1}}"})

# Cart mutations.
gql("add-cart", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 2) { username totalItems totalPrice items { quantity unitPrice product { id price } } } }",
    {"p": "{{gp1}}"})
gql("add-cart-second", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 1) { totalItems items { quantity product { id } } } }",
    {"p": "{{gp2}}"})
gql("add-cart-zero", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 0) { totalItems } }", {"p": "{{gp1}}"})
gql("add-cart-missing", 'mutation { addCartItem(productId: "999999", quantity: 1) { totalItems } }')
gql("add-cart-too-many", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 1000000) { totalItems } }",
    {"p": "{{gp1}}"})
gql("add-cart-other-user", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 1, username: \"gqluser2\") { totalItems } }",
    {"p": "{{gp1}}"})
gql("add-cart-admin-for-user", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 1, username: \"gqluser2\") { username totalItems } }",
    {"p": "{{gp1}}"}, auth="gadm")
gql("add-cart-admin-blank", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 1, username: \"  \") { username } }",
    {"p": "{{gp1}}"}, auth="gadm")
gql("cart-own-name", '{ cart(username: "gqluser1") { username totalItems } }')
gql("cart-other", '{ cart(username: "gqluser2") { username } }')
gql("cart-admin-other", '{ cart(username: "gqluser2") { username totalItems items { quantity } } }', auth="gadm")
gql("cart-admin-unknown", '{ cart(username: "nobody-here") { username totalItems items { quantity } } }', auth="gadm")
gql("mixed-cart", "query PrivateOperationMarker($privateOwner: String) { visible: cart { username totalItems } "
    "...PrivateSelection } fragment PrivateSelection on Query { privateAliasMarker: cart(username: $privateOwner) { username } }",
    {"privateOwner": "gqluser2"})
gql("update-cart", "mutation U($p: ID!) { updateCartItem(productId: $p, quantity: 5) { totalItems items { quantity } } }",
    {"p": "{{gp1}}"})
gql("update-cart-zero", "mutation U($p: ID!) { updateCartItem(productId: $p, quantity: 0) { totalItems items { quantity } } }",
    {"p": "{{gp2}}"})
gql("update-cart-negative", "mutation U($p: ID!) { updateCartItem(productId: $p, quantity: -1) { totalItems } }",
    {"p": "{{gp1}}"})
gql("update-cart-absent", 'mutation { updateCartItem(productId: "999999", quantity: 1) { totalItems } }')
gql("remove-cart-absent", "mutation R($p: ID!) { removeCartItem(productId: $p) { totalItems } }", {"p": "{{gp2}}"})
gql("carts-admin", "{ carts(size: 5) { total page size items { username totalItems totalPrice items { quantity product { id } } } } }",
    auth="gadm")
gql("carts-user", "{ carts { total } }")
gql("carts-bad-page", "{ carts(page: -1) { total } }", auth="gadm")

# Orders.
gql("checkout-invalid-zip", 'mutation { checkout(address: {street: "a", city: "b", state: "c", zipCode: "x", country: "d"}) { id } }')
gql("checkout-blank", 'mutation { checkout(address: {street: " ", city: "b", state: "c", zipCode: "00-001", country: "d"}) { id } }')
gql("checkout-missing-field", 'mutation { checkout(address: {street: "a", city: "b", state: "c", zipCode: "00-001"}) { id } }')
gql("checkout", "mutation C($a: AddressInput!) { checkout(address: $a) { id username status totalAmount reservationExpiresAt "
    "shippingAddress { street city state zipCode country } items { id productId productName quantity unitPrice totalPrice } } }",
    {"a": ADDRESS}, save={"go1": "data.checkout.id"})
gql("checkout-empty-cart", "mutation C($a: AddressInput!) { checkout(address: $a) { id } }", {"a": ADDRESS})
gql("order", "query O($id: ID!) { order(id: $id) { id status totalAmount items { productName quantity } } }", {"id": "{{go1}}"})
gql("order-other-user", "query O($id: ID!) { order(id: $id) { id } }", {"id": "{{go1}}"}, auth="gu2")
gql("order-admin", "query O($id: ID!) { order(id: $id) { id username items { id } } }", {"id": "{{go1}}"}, auth="gadm")
gql("order-missing", '{ order(id: "999999") { id } }')
gql("orders-own", "{ orders { total page size items { id status items { productId } } } }")
gql("orders-own-status", "{ orders(status: PENDING) { total } }")
gql("orders-own-paid", "{ orders(status: PAID) { total } }")
gql("orders-other", '{ orders(username: "gqluser2") { total } }')
gql("orders-admin", "{ orders(size: 3) { total items { id username } } }", auth="gadm")
gql("orders-admin-user", '{ orders(username: "gqluser1") { total items { id } } }', auth="gadm")
gql("orders-only-total", "{ orders { total } }")
gql("orders-unset-variables", "query O($username: String, $status: OrderStatus, $page: Int, $size: Int) { orders(username: $username, status: $status, page: $page, size: $size) { total page size } }", {})
gql("orders-unset-variables-other", "query O($username: String, $page: Int, $size: Int) { orders(username: $username, page: $page, size: $size) { total } }", {"username": "gqluser2"})
gql("products-null-variables", "query P($o: Int, $l: Int) { products(offset: $o, limit: $l) { offset limit } }", {"o": None, "l": None})
gql("orders-bad-size", "{ orders(size: 101) { total } }")
gql("status-user", 'mutation S($id: ID!) { updateOrderStatus(id: $id, status: SHIPPED) { status } }', {"id": "{{go1}}"})
gql("status-invalid-move", 'mutation S($id: ID!) { updateOrderStatus(id: $id, status: DELIVERED) { status } }',
    {"id": "{{go1}}"}, auth="gadm")
gql("status-same", 'mutation S($id: ID!) { updateOrderStatus(id: $id, status: PENDING) { status } }',
    {"id": "{{go1}}"}, auth="gadm")
gql("status-missing", 'mutation { updateOrderStatus(id: "999999", status: PAID) { status } }', auth="gadm")
gql("cancel-other", 'mutation C($id: ID!) { cancelOrder(id: $id) { status } }', {"id": "{{go1}}"}, auth="gu2")
gql("cancel", 'mutation C($id: ID!) { cancelOrder(id: $id) { id status updatedAt } }', {"id": "{{go1}}"})
gql("cancel-again", 'mutation C($id: ID!) { cancelOrder(id: $id) { status } }', {"id": "{{go1}}"})
gql("cancel-missing", 'mutation { cancelOrder(id: "999999") { status } }')
gql("orders-after-cancel", "{ orders { total items { status } } }")
gql("add-cart-again", "mutation A($p: ID!) { addCartItem(productId: $p, quantity: 1) { totalItems } }", {"p": "{{gp2}}"})
gql("checkout-2", "mutation C($a: AddressInput!) { checkout(address: $a) { id status } }", {"a": ADDRESS},
    save={"go2": "data.checkout.id"})
gql("status-paid", 'mutation S($id: ID!) { updateOrderStatus(id: $id, status: PAID) { status } }', {"id": "{{go2}}"},
    auth="gadm")
gql("status-cancel-admin", 'mutation S($id: ID!) { updateOrderStatus(id: $id, status: CANCELLED) { status } }',
    {"id": "{{go2}}"}, auth="gadm")
gql("clear-cart", "mutation { clearCart { username totalItems items { quantity } } }")
gql("clear-cart-other", 'mutation { clearCart(username: "gqluser2") { totalItems } }')
gql("clear-cart-admin", 'mutation { clearCart(username: "gqluser2") { username totalItems } }', auth="gadm")

# Products and inventory (admin).
create = ("mutation P($i: ProductCreateInput!) { createProduct(input: $i) { id name description price stockQuantity "
          "category imageUrl } }")
gql("create-user", create, {"i": {"name": "Graph Lamp", "description": "Lamp", "price": "10.50", "stockQuantity": 3,
                                  "category": "Home"}})
gql("create", create, {"i": {"name": "Graph Lamp", "description": "Lamp", "price": "10.50", "stockQuantity": 3,
                             "category": "Home", "imageUrl": "https://example.com/g.png"}}, auth="gadm",
    save={"gnew": "data.createProduct.id"})
gql("create-no-image", create, {"i": {"name": "Graph Bulb", "description": "Bulb", "price": " 1 2.5 ",
                                      "stockQuantity": 0, "category": "Home"}}, auth="gadm",
    save={"gnew2": "data.createProduct.id"})
gql("create-bad-price", create, {"i": {"name": "Graph X", "description": "X", "price": "abc", "stockQuantity": 1,
                                       "category": "Home"}}, auth="gadm")
gql("create-zero-price", create, {"i": {"name": "Graph X", "description": "X", "price": "0", "stockQuantity": 1,
                                        "category": "Home"}}, auth="gadm")
gql("create-exp-price", create, {"i": {"name": "Graph Exp", "description": "X", "price": "1E+1", "stockQuantity": 1,
                                       "category": "Home"}}, auth="gadm")
gql("create-short-name", create, {"i": {"name": "Gx", "description": "X", "price": "1", "stockQuantity": 1,
                                        "category": "Home"}}, auth="gadm")
gql("create-duplicate", create, {"i": {"name": "Graph Lamp", "description": "Lamp", "price": "10.50",
                                       "stockQuantity": 3, "category": "Home"}}, auth="gadm")
gql("create-missing-field", 'mutation { createProduct(input: {name: "Graph Y", price: "1", stockQuantity: 1, category: "H"}) { id } }',
    auth="gadm")
update = "mutation U($id: ID!, $i: ProductUpdateInput!) { updateProduct(id: $id, input: $i) { id name price stockQuantity category imageUrl } }"
gql("update", update, {"id": "{{gnew}}", "i": {"price": "11", "category": "Garden"}}, auth="gadm")
gql("update-stock", update, {"id": "{{gnew}}", "i": {"stockQuantity": 9}}, auth="gadm", wait=1)
gql("update-empty", update, {"id": "{{gnew}}", "i": {}}, auth="gadm")
gql("update-nulls", update, {"id": "{{gnew}}", "i": {"name": None, "price": None}}, auth="gadm")
gql("update-blank-name", update, {"id": "{{gnew}}", "i": {"name": "  "}}, auth="gadm")
gql("update-missing", update, {"id": "999999", "i": {"name": "Whatever"}}, auth="gadm")
gql("update-user", update, {"id": "{{gnew}}", "i": {"name": "Whatever"}})
adjust = ("mutation A($id: ID!, $i: InventoryAdjustmentInput!) { adjustInventory(productId: $id, input: $i) { id productId "
          "orderId type delta quantityAfter actor reason requestId createdAt } }")
gql("adjust", adjust, {"id": "{{gnew}}", "i": {"delta": 4, "reason": "Recount", "requestId": "0f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm", wait=1)
gql("adjust-replay", adjust, {"id": "{{gnew}}", "i": {"delta": 4, "reason": "Recount", "requestId": "0f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm")
gql("adjust-conflict", adjust, {"id": "{{gnew}}", "i": {"delta": 5, "reason": "Recount", "requestId": "0f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm")
gql("adjust-zero", adjust, {"id": "{{gnew}}", "i": {"delta": 0, "reason": "x", "requestId": "1f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm")
gql("adjust-blank-reason", adjust, {"id": "{{gnew}}", "i": {"delta": 1, "reason": " ", "requestId": "2f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm")
gql("adjust-bad-uuid", adjust, {"id": "{{gnew}}", "i": {"delta": 1, "reason": "x", "requestId": "nope"}}, auth="gadm")
gql("adjust-short-uuid", adjust, {"id": "{{gnew}}", "i": {"delta": 1, "reason": "Short", "requestId": "1-2-3-4-5"}},
    auth="gadm")
gql("adjust-negative", adjust, {"id": "{{gnew}}", "i": {"delta": -1000, "reason": "x", "requestId": "3f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm")
gql("adjust-missing", adjust, {"id": "999999", "i": {"delta": 1, "reason": "x", "requestId": "4f8fad5b-d9cb-469f-a165-70867728950e"}},
    auth="gadm")
gql("adjust-user", adjust, {"id": "{{gnew}}", "i": {"delta": 1, "reason": "x", "requestId": "5f8fad5b-d9cb-469f-a165-70867728950e"}})
gql("inventory", "{ inventory(size: 3) { total page size items { productId name category availableQuantity stockStatus lastChangedAt } } }",
    auth="gadm")
gql("inventory-filters", '{ inventory(search: "graph", status: LOW_STOCK, lowStockThreshold: 50) { total items { name availableQuantity stockStatus } } }',
    auth="gadm")
gql("inventory-category", '{ inventory(category: "garden") { total items { name } } }', auth="gadm")
gql("inventory-bad-threshold", "{ inventory(lowStockThreshold: 0) { total } }", auth="gadm")
gql("inventory-user", "{ inventory { total } }")
gql("inventory-item", "query I($id: ID!) { inventoryItem(productId: $id) { productId name availableQuantity stockStatus } }",
    {"id": "{{gnew}}"}, auth="gadm")
gql("inventory-item-missing", '{ inventoryItem(productId: "999999") { productId } }', auth="gadm")
gql("movements", "query M($id: ID!) { inventoryMovements(productId: $id) { total page size items { productId type delta quantityAfter actor reason requestId } } }",
    {"id": "{{gnew}}"}, auth="gadm")
gql("movements-missing", '{ inventoryMovements(productId: "999999") { total } }', auth="gadm")
gql("movements-user", "query M($id: ID!) { inventoryMovements(productId: $id) { total } }", {"id": "{{gnew}}"})
gql("delete-user", "mutation D($id: ID!) { deleteProduct(id: $id) }", {"id": "{{gnew2}}"})
gql("delete", "mutation D($id: ID!) { deleteProduct(id: $id) }", {"id": "{{gnew2}}"}, auth="gadm")
gql("delete-again", "mutation D($id: ID!) { deleteProduct(id: $id) }", {"id": "{{gnew2}}"}, auth="gadm")
gql("delete-referenced", "mutation D($id: ID!) { deleteProduct(id: $id) }", {"id": "{{gp2}}"}, auth="gadm")
gql("mixed-mutations", "mutation M($p: ID!) { a: addCartItem(productId: $p, quantity: 1) { totalItems } "
    "b: addCartItem(productId: \"999999\", quantity: 1) { totalItems } c: clearCart { totalItems } }", {"p": "{{gp1}}"})

Q = '{"query":"{ cart { username } }"}'
case("ct-missing", "POST", "/api/v1/graphql", Q, auth="gu1", headers={"Content-Type": ""})
case("ct-xml", "POST", "/api/v1/graphql", Q, auth="gu1", headers={"Content-Type": "application/xml"})
case("ct-charset", "POST", "/api/v1/graphql", Q, auth="gu1", headers={"Content-Type": "application/json;charset=UTF-8"})
case("ct-graphql-response", "POST", "/api/v1/graphql", Q, auth="gu1", headers={"Content-Type": "application/graphql-response+json"})
case("ct-garbage", "POST", "/api/v1/graphql", Q, auth="gu1", headers={"Content-Type": "garbage"})
case("options", "OPTIONS", "/api/v1/graphql", auth="gu1")
case("head", "HEAD", "/api/v1/graphql", auth="gu1")
case("delete", "DELETE", "/api/v1/graphql", auth="gu1")
case("get-no-token", "GET", "/api/v1/graphql")
case("opname-number", "POST", "/api/v1/graphql", '{"query":"{ cart { username } }","operationName":5}', auth="gu1")
case("extensions-string", "POST", "/api/v1/graphql", '{"query":"{ cart { username } }","extensions":"x"}', auth="gu1")
case("unknown-key", "POST", "/api/v1/graphql", '{"query":"{ cart { username } }","foo":1}', auth="gu1")
case("query-null", "POST", "/api/v1/graphql", '{"query":null}', auth="gu1")
case("query-empty", "POST", "/api/v1/graphql", '{"query":""}', auth="gu1")
case("body-string", "POST", "/api/v1/graphql", '"x"', auth="gu1")
case("body-null", "POST", "/api/v1/graphql", 'null', auth="gu1")
case("body-spaces", "POST", "/api/v1/graphql", '   ', auth="gu1")
case("trailing", "POST", "/api/v1/graphql", Q + ' x', auth="gu1")
case("dup-key", "POST", "/api/v1/graphql", '{"query":"{ cart { username } }","query":"{ cart { totalItems } }"}', auth="gu1")
case("both-bad", "POST", "/api/v1/graphql", '{"variables":1,"query":2}', auth="gu1")
case("nulls", "POST", "/api/v1/graphql", '{"query":"{ cart { username } }","operationName":null,"variables":null,"extensions":null}', auth="gu1")
for name, accept in [("xml-json", "application/xml, application/json"),
                     ("q", "application/json;q=0.5, application/graphql-response+json"),
                     ("app-star", "application/*"), ("html", "text/html"), ("garbage", "garbage"),
                     ("json-q0", "application/json;q=0")]:
    case(f"accept-{name}", "POST", "/api/v1/graphql", Q, auth="gu1", headers={"Accept": accept})
case("graphiql-query", "GET", "/api/v1/graphiql?x=1")
case("graphiql-host", "GET", "/api/v1/graphiql", headers={"Host": "example.com", "X-Forwarded-Proto": "https"})
case("graphiql-head", "HEAD", "/api/v1/graphiql?path=/x")
gql("int-variable-long", "query P($n: Int!) { products(limit: $n) { total } }", {"n": 3000000000})
gql("int-variable-float", "query P($n: Int!) { products(limit: $n) { total } }", {"n": 1.5})
gql("string-variable-number", "query C($u: String) { cart(username: $u) { username } }", {"u": 5})
gql("bool-variable-string", "query P($b: Boolean) { products(inStockOnly: $b, limit: 1) { total } }", {"b": "yes"})
gql("id-variable-bool", "query P($id: ID!) { product(id: $id) { id } }", {"id": True})
gql("enum-variable-bad", "query O($s: OrderStatus) { orders(status: $s) { total } }", {"s": "SOLD"})
gql("enum-as-string-literal", '{ orders(status: "PAID") { total } }')
gql("id-literal-bool", "{ product(id: true) { id } }")
gql("bool-literal-int", "{ products(inStockOnly: 1) { total } }")
gql("fragment-duplicate", "{ ...F } fragment F on Query { cart { username } } fragment F on Query { cart { username } }")
gql("anonymous-and-named", "{ cart { username } } query B { cart { username } }")
gql("only-fragment", "fragment F on Query { cart { username } }")
gql("unknown-type-condition", "{ ... on Nope { cart { username } } }")
gql("nested-unknown-field", "{ cart { items { nope } } }")
gql("bad-character", "{ cart % }")
gql("multi-line-syntax", "query {\n  cart {\n    username\n  ")

# Traffic summary rows.
traced = {"X-Client-Session-Id": SESSION}
gql("traced-success", "query Mine { cart { username } }", headers=traced)
gql("traced-partial", "query PrivateOperationMarker($privateOwner: String) { visible: cart { username totalItems } "
    "...PrivateSelection } fragment PrivateSelection on Query { privateAliasMarker: cart(username: $privateOwner) { username } }",
    {"privateOwner": "gqluser2"}, headers=traced)
gql("traced-denied", "{ inventory { total } }", headers=traced)
gql("traced-invalid", "query {", headers=traced)
gql("traced-validation", "{ nope }", headers=traced, accept="application/graphql-response+json")
gql("traced-unresolved", multi, headers=traced)
gql("traced-mutation", "mutation { clearCart { totalItems } __typename }", headers=traced)
case("traced-no-token", "POST", "/api/v1/graphql", {"query": "{ cart { username } }"}, headers=traced)
case("traced-batch", "POST", "/api/v1/graphql", '[{"query":"{ cart { username } }"}]', auth="gu1", headers=traced)
case("traced-malformed", "POST", "/api/v1/graphql", '{"query":', auth="gu1", headers=traced)
gql("traced-bad-session", "{ cart { username } }", headers={"X-Client-Session-Id": "not a session"})
case("traffic-logs", "GET", "/api/v1/traffic/logs?size=20", auth="gu1", headers=traced, wait=2)
cases.append({"name": "gql-traffic-db", "profiles": ["local"],
              "db": "SELECT method, path, status, client_session_id, owner_username, query_string, request_headers, "
                    "request_body, response_headers, response_content_type, request_content_type, "
                    "regexp_replace(response_body, '[0-9a-f-]{36}', '<uuid>', 'g') AS response_body, "
                    "response_body_original_length, request_body_original_length "
                    "FROM traffic_log WHERE path = '/api/v1/graphql' ORDER BY response_body, status, owner_username"})

out = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "cases", "90-graphql.json")
with open(out, "w", encoding="utf-8") as handle:
    json.dump(cases, handle, indent=1)
    handle.write("\n")
print(f"{len(cases)} cases written to {os.path.normpath(out)}")
