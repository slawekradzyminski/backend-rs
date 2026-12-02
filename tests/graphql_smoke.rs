//! GraphQL end to end, in process, through the HTTP router: a products query and a cart
//! mutation with a JWT from sign-in, the documented syntax and validation error texts and
//! classifications (200 as JSON, 400 as `application/graphql-response+json`), the depth (20),
//! complexity (1000), 64 KiB and batching limits, the 401 of an anonymous call and the
//! per-field `Access denied` of a non-admin, the POST-only route (GET 405) and the `GraphiQL`
//! redirect. It also guards `src/graphql/introspection.json`, the fixed document introspection
//! is served from: its types must match the SDL (`commerce.graphqls`) and the live schema, so a
//! schema change without regenerating the document fails here.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use axum::body::Body;
use axum::http::Request;
use common::{Reply, json_field, request, seeded_app, send, send_json};
use serde_json::{Value, json};

const PATH: &str = "/api/v1/graphql";
const GRAPHQL_RESPONSE: &str = "application/graphql-response+json";
const INTROSPECTION: &str = include_str!("../src/graphql/introspection.json");
const SDL: &str = include_str!("../src/graphql/commerce.graphqls");
/// The built-in scalars the SDL uses without declaring them.
const BUILT_IN_SCALARS: [&str; 5] = ["String", "Int", "Float", "Boolean", "ID"];

async fn token(app: &axum::Router, username: &str, password: &str) -> String {
    let signin = send_json(
        app,
        "POST",
        "/api/v1/users/signin",
        None,
        &json!({"username": username, "password": password}).to_string(),
    )
    .await;
    assert_eq!(signin.status, 200, "{}", signin.text());
    json_field(&signin, "token")
}

async fn admin_token(app: &axum::Router) -> String {
    token(app, "admin", "LocalDemoAdmin123!").await
}

/// A raw POST to the GraphQL endpoint.
async fn post_raw(
    app: &axum::Router,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let mut builder = Request::builder()
        .method("POST")
        .uri(PATH)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    for (key, value) in headers {
        builder = builder.header(*key, *value);
    }
    send(app, builder.body(Body::from(body)).unwrap()).await
}

/// A GraphQL request `{query, variables}` with the given extra headers.
async fn graphql_with(
    app: &axum::Router,
    token: &str,
    headers: &[(&str, &str)],
    query: &str,
    variables: Value,
) -> Reply {
    let body = json!({"query": query, "variables": variables}).to_string();
    post_raw(app, Some(token), headers, body.into_bytes()).await
}

/// A plain JSON GraphQL request: 200 and the parsed body.
async fn graphql(app: &axum::Router, token: &str, query: &str) -> Value {
    let reply = graphql_with(app, token, &[], query, json!({})).await;
    assert_eq!(reply.status, 200, "{query}: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("application/json"));
    body(&reply)
}

fn body(reply: &Reply) -> Value {
    serde_json::from_slice(&reply.body).unwrap()
}

/// The named types of the fixed introspection document without the introspection types and
/// built-in scalars, each with its member names (fields, input fields or enum values).
fn introspection_types() -> BTreeMap<String, BTreeSet<String>> {
    let document: Value = serde_json::from_str(INTROSPECTION).unwrap();
    let names = |list: &Value| -> BTreeSet<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .map(|member| member["name"].as_str().unwrap().to_owned())
            .collect()
    };
    document["types"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ty| {
            let name = ty["name"].as_str()?;
            if name.starts_with("__") || BUILT_IN_SCALARS.contains(&name) {
                return None;
            }
            let members = match ty["kind"].as_str()? {
                "OBJECT" | "INTERFACE" => names(&ty["fields"]),
                "INPUT_OBJECT" => names(&ty["inputFields"]),
                "ENUM" => names(&ty["enumValues"]),
                _ => BTreeSet::new(),
            };
            Some((name.to_owned(), members))
        })
        .collect()
}

/// The types the SDL declares, each with its member names.
fn sdl_types() -> BTreeMap<String, BTreeSet<String>> {
    use async_graphql::parser::types::{TypeKind, TypeSystemDefinition};
    let document = async_graphql::parser::parse_schema(SDL).unwrap();
    document
        .definitions
        .into_iter()
        .filter_map(|definition| match definition {
            TypeSystemDefinition::Type(ty) => Some(ty.node),
            _ => None,
        })
        .map(|ty| {
            let members: BTreeSet<String> = match ty.kind {
                TypeKind::Object(object) => object
                    .fields
                    .iter()
                    .map(|field| field.node.name.node.to_string())
                    .collect(),
                TypeKind::Interface(interface) => interface
                    .fields
                    .iter()
                    .map(|field| field.node.name.node.to_string())
                    .collect(),
                TypeKind::InputObject(input) => input
                    .fields
                    .iter()
                    .map(|field| field.node.name.node.to_string())
                    .collect(),
                TypeKind::Enum(enumeration) => enumeration
                    .values
                    .iter()
                    .map(|value| value.node.value.node.to_string())
                    .collect(),
                TypeKind::Scalar | TypeKind::Union(_) => BTreeSet::new(),
            };
            (ty.name.node.to_string(), members)
        })
        .collect()
}

/// The fixed introspection document and the SDL declare the same types with the same
/// fields, input fields and enum values: regenerate `introspection.json` with the schema.
#[test]
fn introspection_document_matches_the_sdl() {
    let document: Value = serde_json::from_str(INTROSPECTION).unwrap();
    assert_eq!(document["queryType"]["name"], "Query");
    assert_eq!(document["mutationType"]["name"], "Mutation");
    assert_eq!(document["subscriptionType"], Value::Null);
    let served = introspection_types();
    let declared = sdl_types();
    assert_eq!(
        served.keys().collect::<Vec<_>>(),
        declared.keys().collect::<Vec<_>>(),
        "type names of introspection.json and commerce.graphqls differ"
    );
    assert_eq!(
        served, declared,
        "members of introspection.json and commerce.graphqls differ"
    );
}

#[tokio::test]
async fn introspection_is_served_from_the_fixed_document_and_its_types_are_live() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let token = admin_token(&app).await;

    // `__schema` answers the fixed document's type list, in its order.
    let document: Value = serde_json::from_str(INTROSPECTION).unwrap();
    let expected: Vec<&str> = document["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ty| ty["name"].as_str().unwrap())
        .collect();
    let schema = graphql(&app, &token, "{ __schema { types { name } } }").await;
    assert_eq!(schema.get("errors"), None, "{schema}");
    let names: Vec<&str> = schema["data"]["__schema"]["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ty| ty["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, expected);

    // The live schema validates the document: an inline fragment on a type it does not know
    // is an `UnknownType` error; on every type of the fixed document it is not.
    let unknown_type = |reply: &Value| -> Vec<String> {
        reply["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|error| error["message"].as_str())
            .filter(|message| message.contains("(UnknownType)"))
            .map(str::to_owned)
            .collect()
    };
    let probe = |name: &str| format!("{{ __typename ... on {name} {{ __typename }} }}");
    let sentinel = graphql(&app, &token, &probe("NoSuchType")).await;
    assert_eq!(
        unknown_type(&sentinel),
        ["Validation error (UnknownType) : Unknown type 'NoSuchType'"]
    );
    for name in introspection_types().keys() {
        let reply = graphql(&app, &token, &probe(name)).await;
        assert_eq!(
            unknown_type(&reply),
            Vec::<String>::new(),
            "{name} of introspection.json is not in the live schema"
        );
    }
}

#[tokio::test]
async fn products_query_and_cart_mutation_with_a_jwt() {
    let Some(app) = seeded_app(&[("APP_BOOTSTRAP_PRODUCTS_ENABLED", "true")]).await else {
        return;
    };
    let token = admin_token(&app).await;

    let products = graphql(
        &app,
        &token,
        "{ products(limit: 2) { total offset limit items { id name price stockQuantity category } } }",
    )
    .await;
    assert_eq!(products.get("errors"), None, "{products}");
    let page = &products["data"]["products"];
    assert_eq!(page["total"], 8);
    assert_eq!(page["offset"], 0);
    assert_eq!(page["limit"], 2);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(2));
    let first = &page["items"][0];
    assert_eq!(first["name"], "iPhone 13 Pro");
    // Money is an exact decimal string.
    assert_eq!(first["price"], "999.99");
    assert_eq!(first["stockQuantity"], 50);
    assert_eq!(first["category"], "Electronics");
    let id = first["id"].as_str().unwrap().to_owned();

    let added = graphql_with(
        &app,
        &token,
        &[],
        "mutation Add($id: ID!) { addCartItem(productId: $id, quantity: 2) \
         { username totalItems totalPrice items { quantity unitPrice product { id name } } } }",
        json!({"id": id}),
    )
    .await;
    assert_eq!(added.status, 200, "{}", added.text());
    let added = body(&added);
    assert_eq!(added.get("errors"), None, "{added}");
    assert_eq!(
        added["data"]["addCartItem"],
        json!({
            "username": "admin",
            "totalItems": 2,
            "totalPrice": "1999.98",
            "items": [{
                "quantity": 2,
                "unitPrice": "999.99",
                "product": {"id": id, "name": "iPhone 13 Pro"}
            }]
        })
    );
}

#[tokio::test]
async fn syntax_and_validation_errors_use_the_documented_texts() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let token = admin_token(&app).await;

    let syntax_error = json!({"errors": [{
        "message": "Invalid syntax with offending token '<EOF>' at line 1 column 12",
        "locations": [{"line": 1, "column": 12}],
        "extensions": {"classification": "InvalidSyntax"}
    }]});
    // As JSON the request is 200 with errors only (no `data`: execution never started).
    assert_eq!(graphql(&app, &token, "{ products(").await, syntax_error);
    // As a GraphQL response the same request is 400.
    let strict = graphql_with(
        &app,
        &token,
        &[("accept", GRAPHQL_RESPONSE)],
        "{ products(",
        json!({}),
    )
    .await;
    assert_eq!(strict.status, 400);
    assert_eq!(strict.header("content-type"), Some(GRAPHQL_RESPONSE));
    assert_eq!(body(&strict), syntax_error);

    let validation_error = json!({"errors": [{
        "message": "Validation error (FieldUndefined@[nope]) : Field 'nope' in type 'Query' is undefined",
        "locations": [{"line": 1, "column": 3}],
        "extensions": {"classification": "ValidationError"}
    }]});
    assert_eq!(graphql(&app, &token, "{ nope }").await, validation_error);
    let strict = graphql_with(
        &app,
        &token,
        &[("accept", GRAPHQL_RESPONSE)],
        "{ nope }",
        json!({}),
    )
    .await;
    assert_eq!(strict.status, 400);
    assert_eq!(body(&strict), validation_error);

    let missing = graphql(&app, &token, "{ product { id } }").await;
    assert_eq!(
        missing["errors"][0]["message"],
        "Validation error (MissingFieldArgument@[product]) : Missing field argument 'id'"
    );
    assert_eq!(
        missing["errors"][0]["extensions"]["classification"],
        "ValidationError"
    );
    assert_eq!(missing.get("data"), None);

    // A request that executes is 200 in both media types.
    let ok = graphql_with(
        &app,
        &token,
        &[("accept", GRAPHQL_RESPONSE)],
        "{ __typename }",
        json!({}),
    )
    .await;
    assert_eq!(ok.status, 200);
    assert_eq!(body(&ok), json!({"data": {"__typename": "Query"}}));
}

#[tokio::test]
async fn depth_complexity_size_and_batching_limits() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let token = admin_token(&app).await;
    let aborted = |message: &str| {
        json!({"errors": [{
            "message": message,
            "extensions": {"classification": "ExecutionAborted"}
        }]})
    };
    let nested = |of_types: usize| {
        format!(
            "{{ __schema {{ types {{ fields {{ type {{ {} name {} }} }} }} }} }}",
            "ofType { ".repeat(of_types),
            "} ".repeat(of_types)
        )
    };

    // `__schema` 1, `types` 2, `fields` 3, `type` 4, then one level per `ofType` and `name`.
    let deepest = graphql(&app, &token, &nested(15)).await;
    assert_eq!(deepest.get("errors"), None, "{deepest}");
    let too_deep = graphql(&app, &token, &nested(16)).await;
    // An aborted operation has no source location and no `data`.
    assert_eq!(too_deep, aborted("maximum query depth exceeded 21 > 20"));

    // 1 + 101 * (1 + 4) per page, twice.
    let page = "products(limit: 101) { items { id name price description } }";
    let complex = graphql(&app, &token, &format!("{{ a: {page} b: {page} }}")).await;
    assert_eq!(
        complex,
        aborted("maximum query complexity exceeded 1012 > 1000")
    );

    // 64 KiB is the largest body; the filter answers before authentication.
    let padded = |len: usize| {
        let mut body = br#"{"query":"{ __typename }"}"#.to_vec();
        body.resize(len, b' ');
        body
    };
    let largest = post_raw(&app, Some(&token), &[], padded(65_536)).await;
    assert_eq!(largest.status, 200, "{}", largest.text());
    assert_eq!(body(&largest), json!({"data": {"__typename": "Query"}}));
    let oversized = post_raw(&app, None, &[], padded(65_537)).await;
    assert_eq!(oversized.status, 413);
    assert_eq!(
        oversized.text(),
        r#"{"errors":[{"message":"GraphQL request exceeds 64 KiB"}]}"#
    );

    let batch = post_raw(
        &app,
        None,
        &[],
        br#" [{"query":"{ __typename }"}]"#.to_vec(),
    )
    .await;
    assert_eq!(batch.status, 400);
    assert_eq!(
        batch.text(),
        r#"{"errors":[{"message":"GraphQL HTTP batching is not supported"}]}"#
    );
}

#[tokio::test]
async fn anonymous_calls_are_401_and_admin_fields_denied_per_field() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };

    // The URL rule: an anonymous call never reaches GraphQL.
    let anonymous = post_raw(
        &app,
        None,
        &[],
        br#"{"query":"{ products { total } }"}"#.to_vec(),
    )
    .await;
    assert_eq!(anonymous.status, 401);
    assert_eq!(
        anonymous.header("content-type"),
        Some("application/json;charset=UTF-8")
    );
    assert_eq!(
        anonymous.text(),
        "{\n    \"message\": \"Unauthorized\"\n}\n"
    );

    // A customer reaches GraphQL, but an admin-only field fails alone with `FORBIDDEN`.
    let client = token(&app, "client", "client").await;
    let denied = graphql(&app, &client, "{ carts { total } __typename }").await;
    assert_eq!(
        denied,
        json!({
            "errors": [{
                "message": "Access denied",
                "locations": [],
                "path": ["carts"],
                "extensions": {"code": "FORBIDDEN", "classification": "FORBIDDEN"}
            }],
            "data": {"carts": null, "__typename": "Query"}
        })
    );
    let mutation = graphql(&app, &client, "mutation { deleteProduct(id: 1) }").await;
    assert_eq!(mutation["errors"][0]["message"], "Access denied");
    assert_eq!(mutation["errors"][0]["extensions"]["code"], "FORBIDDEN");
    assert_eq!(mutation["data"], json!({"deleteProduct": null}));
}

#[tokio::test]
async fn only_post_is_served_and_graphiql_redirects_to_the_endpoint() {
    let Some(app) = seeded_app(&[]).await else {
        return;
    };
    let token = admin_token(&app).await;
    let auth = format!("Bearer {token}");

    // GET is not supported: 405 with `Allow: POST`; other methods are the plain 404.
    let get = request(&app, "GET", PATH, &[("authorization", &auth)]).await;
    assert_eq!(get.status, 405);
    assert_eq!(get.header("allow"), Some("POST"));
    let get_with_query = request(
        &app,
        "GET",
        "/api/v1/graphql?query=%7B__typename%7D",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(get_with_query.status, 405);
    let put = request(&app, "PUT", PATH, &[("authorization", &auth)]).await;
    assert_eq!(put.status, 404);
    let anonymous_get = request(&app, "GET", PATH, &[]).await;
    assert_eq!(anonymous_get.status, 401);

    // POST takes JSON only.
    let graphql_body = send(
        &app,
        Request::builder()
            .method("POST")
            .uri(PATH)
            .header("authorization", &auth)
            .header("content-type", "application/graphql")
            .body(Body::from("{ __typename }"))
            .unwrap(),
    )
    .await;
    assert_eq!(graphql_body.status, 415);

    let redirect = request(&app, "GET", "/api/v1/graphiql", &[]).await;
    assert_eq!(redirect.status, 307);
    let location = redirect.header("location").unwrap_or_default();
    assert!(
        location.ends_with("/api/v1/graphiql?path=/api/v1/graphql"),
        "{location}"
    );
    let page = request(&app, "GET", "/api/v1/graphiql?path=/api/v1/graphql", &[]).await;
    assert_eq!(page.status, 200);
    assert_eq!(page.header("content-type"), Some("text/html"));
}
