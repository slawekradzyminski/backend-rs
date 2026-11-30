//! One gRPC call for the parity harness (`scripts/parity/run.py`, cases with `"grpc"`):
//!
//! ```text
//! grpc_probe <http://host:port> <Method> '<request JSON>' '<metadata JSON>' [timeout-ms]
//! ```
//!
//! prints `{"code", "message", "response", "correlation"}`: the status code and description,
//! the response message as JSON (`snake_case` fields, enums as numbers) and whether the trailers
//! carried an `x-correlation-id` (its value replaced by `<id>`).

use std::time::Duration;

use backend_rs::grpc::health_proto::health_client::HealthClient;
use backend_rs::grpc::proto::inventory_service_client::InventoryServiceClient;
use serde_json::{Value, json};
use tonic::metadata::MetadataMap;

fn request<T>(message: T, metadata: &Value, timeout: Option<u64>) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    if let Value::Object(map) = metadata {
        for (key, value) in map {
            if let (Ok(key), Some(Ok(value))) = (
                key.parse::<tonic::metadata::MetadataKey<tonic::metadata::Ascii>>(),
                value.as_str().map(str::parse),
            ) {
                request.metadata_mut().insert(key, value);
            }
        }
    }
    if let Some(ms) = timeout {
        request.set_timeout(Duration::from_millis(ms));
    }
    request
}

fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> T {
    serde_json::from_value(value.clone()).expect("a request message")
}

fn correlation(metadata: &MetadataMap) -> Value {
    Value::Bool(metadata.get("x-correlation-id").is_some())
}

fn outcome<T: serde::Serialize>(result: Result<tonic::Response<T>, tonic::Status>) -> Value {
    match result {
        Ok(response) => json!({
            "code": 0,
            "message": "",
            "response": serde_json::to_value(response.get_ref()).unwrap_or(Value::Null),
            "correlation": correlation(response.metadata()),
        }),
        Err(status) => json!({
            "code": status.code() as i32,
            "message": status.message(),
            "response": Value::Null,
            "correlation": correlation(status.metadata()),
        }),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let address = args[1].clone();
    let method = args[2].as_str();
    let message: Value = serde_json::from_str(&args[3]).expect("request JSON");
    let metadata: Value = serde_json::from_str(&args[4]).expect("metadata JSON");
    let timeout = args.get(5).and_then(|ms| ms.parse().ok());
    let channel = tonic::transport::Endpoint::from_shared(address)
        .expect("an address")
        .connect()
        .await
        .expect("a connection");
    let mut inventory = InventoryServiceClient::new(channel.clone());
    let mut health = HealthClient::new(channel);
    let result = match method {
        "GetStock" => outcome(
            inventory
                .get_stock(request(parse(&message), &metadata, timeout))
                .await,
        ),
        "ListInventory" => outcome(
            inventory
                .list_inventory(request(parse(&message), &metadata, timeout))
                .await,
        ),
        "AdjustStock" => outcome(
            inventory
                .adjust_stock(request(parse(&message), &metadata, timeout))
                .await,
        ),
        "ListStockMovements" => outcome(
            inventory
                .list_stock_movements(request(parse(&message), &metadata, timeout))
                .await,
        ),
        "HealthCheck" => outcome(
            health
                .check(request(parse(&message), &metadata, timeout))
                .await,
        ),
        other => panic!("unknown method {other}"),
    };
    println!("{result}");
}
