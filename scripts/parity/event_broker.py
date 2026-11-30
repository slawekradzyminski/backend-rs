#!/usr/bin/env python3
"""The broker transport of the event feed (slice 7), Java image and Rust side by side.

Starts (containers backend-rs-events-*, host ports 20270-20289) Artemis 2.55.0 with the commerce
event topology of awesome-localstack (`artemis/commerce-events.properties`, copied), one
PostgreSQL per backend and a warehouse_mock ledger per backend on the host. The Java backend
relays to `awesome.commerce.events`, the Rust one (binary on the host, or RUST_IMAGE) to
`aitesters.commerce.events`; both run the local profile with `EVENTS_TRANSPORT=broker`.

Each backend then sees the same story: a checkout, a signed card capture, a customer cancel
(`order.created`, `order.paid`, `order.cancelled`, `card-refund.requested`,
`stock.restore-requested`). The three consumer queues of each address are browsed with the
broker's CLI and compared message by message: body (the feed's event JSON), type, properties,
group and duplicate id; every event must also be marked published. Finally, with the broker
stopped, a new checkout still succeeds and its events wait unpublished, then drain once the
broker is back.

  python3 scripts/parity/event_broker.py [--keep]
"""

import hashlib
import hmac
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import warehouse_mock  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
TOPOLOGY = os.path.abspath(os.path.join(ROOT, "..", "awesome-localstack", "artemis", "commerce-events.properties"))
JAVA_IMAGE = os.environ.get("JAVA_IMAGE", "bc90224a5839")
RUST_IMAGE = os.environ.get("RUST_IMAGE")
RUST_BINARY = os.environ.get("RUST_BINARY", os.path.join(ROOT, "target", "release", "backend-rs"))
ARTEMIS = "apache/artemis:2.55.0@sha256:a192eee9c46e6352625ca9dbf0beebe4a34c363111c628bbb10c4aff1227341d"
POSTGRES = "postgres:16.14-bookworm"
PREFIX = "backend-rs-events"
NETWORK = f"{PREFIX}-net"
PORTS = {"java": 20271, "rust": 20272, "java-db": 20273, "rust-db": 20274, "artemis": 20275,
         "java-ledger": 20276, "rust-ledger": 20277}
ADDRESS = {"java": "awesome.commerce.events", "rust": "aitesters.commerce.events"}
QUEUES = ("warehouse-service", "payment-service", "notification-service")
SECRET = "local-payment-webhook-secret"
KEEP = "--keep" in sys.argv
LEDGERS = {"java": warehouse_mock.Ledger("local-backend-token"), "rust": warehouse_mock.Ledger("local-backend-token")}
results = []


def sh(*command, check=True):
    done = subprocess.run(command, text=True, capture_output=True)
    if check and done.returncode != 0:
        raise SystemExit(f"failed: {' '.join(command)}\n{done.stdout}\n{done.stderr}")
    return done.stdout


def cleanup():
    for name in sh("docker", "ps", "-a", "--format", "{{.Names}}").split():
        if name.startswith(PREFIX):
            sh("docker", "rm", "-f", "-v", name, check=False)
    sh("docker", "network", "rm", NETWORK, check=False)


def check(name, ok, detail=""):
    results.append((name, ok))
    print(f"{'same' if ok else 'DIFF'} {name} {detail}")


def http(port, method, path, body=None, token=None, headers=None):
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    request = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method, data=data)
    request.add_header("Content-Type", "application/json")
    for key, value in (headers or {}).items():
        request.add_header(key, value)
    if token:
        request.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def psql(side, sql):
    return sh("docker", "exec", f"{PREFIX}-{side}-db", "psql", "-U", "postgres", "-d", "testdb", "-At", "-c", sql)


def wait_for(what, probe, seconds=120):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            if probe():
                return True
        except OSError:
            pass
        time.sleep(0.5)
    print(f"timeout: {what}")
    return False


def backend_env(side, db_url, broker_url, ledger_host):
    return {"SPRING_PROFILES_ACTIVE": "local", "SPRING_DATASOURCE_URL": db_url,
            "SPRING_DATASOURCE_USERNAME": "postgres", "SPRING_DATASOURCE_PASSWORD": "postgres",
            "SPRING_ARTEMIS_BROKER_URL": broker_url, "SPRING_ARTEMIS_USER": "admin",
            "SPRING_ARTEMIS_PASSWORD": "admin", "EVENTS_TRANSPORT": "broker",
            "EVENTS_BROKER_ADDRESS": ADDRESS[side], "EVENTS_BROKER_RELAY_INITIAL_DELAY": "PT1S",
            "WAREHOUSE_URL": f"http://{ledger_host}:{PORTS[side + '-ledger']}",
            "WAREHOUSE_STOCK_COMMANDS_RETRY_INTERVAL": "PT1S", "WAREHOUSE_STOCK_COMMANDS_INITIAL_DELAY": "PT1S"}


def start():
    cleanup()
    config = tempfile.mkdtemp(prefix="backend-rs-events-")
    shutil.copy(TOPOLOGY, os.path.join(config, "commerce-events.properties"))
    os.chmod(config, 0o755)
    sh("docker", "network", "create", NETWORK)
    sh("docker", "run", "-d", "--name", f"{PREFIX}-artemis", "--network", NETWORK, "--network-alias", "activemq",
       "-e", "ARTEMIS_USER=admin", "-e", "ARTEMIS_PASSWORD=admin", "-e", "ANONYMOUS_LOGIN=false",
       "-v", f"{config}:/var/lib/artemis-config:ro",
       "-p", f"127.0.0.1:{PORTS['artemis']}:61616", ARTEMIS,
       "run", "--properties", "/var/lib/artemis-config/commerce-events.properties")
    for side in ("java", "rust"):
        warehouse_mock.serve(PORTS[f"{side}-ledger"], LEDGERS[side])
        sh("docker", "run", "-d", "--name", f"{PREFIX}-{side}-db", "--network", NETWORK, "--network-alias", f"{side}-db",
           "-e", "POSTGRES_PASSWORD=postgres", "-e", "POSTGRES_DB=testdb", "--tmpfs", "/var/lib/postgresql/data",
           "-p", f"127.0.0.1:{PORTS[side + '-db']}:5432", POSTGRES)
    for side in ("java", "rust"):
        wait_for(f"{side} database", lambda s=side: subprocess.run(
            ["docker", "exec", f"{PREFIX}-{s}-db", "pg_isready", "-U", "postgres", "-d", "testdb"],
            capture_output=True).returncode == 0)
    time.sleep(1)
    wait_for("artemis", lambda: "AMQ221007" in sh("docker", "logs", f"{PREFIX}-artemis", check=False))
    env = backend_env("java", "jdbc:postgresql://java-db:5432/testdb", "tcp://activemq:61616", "host.docker.internal")
    args = ["docker", "run", "-d", "--name", f"{PREFIX}-java", "--network", NETWORK,
            "--add-host", "host.docker.internal:host-gateway", "-p", f"127.0.0.1:{PORTS['java']}:4001"]
    for key, value in env.items():
        args += ["-e", f"{key}={value}"]
    sh(*args, JAVA_IMAGE)
    process = None
    if RUST_IMAGE:
        env = backend_env("rust", "jdbc:postgresql://rust-db:5432/testdb", "tcp://activemq:61616", "host.docker.internal")
        args = ["docker", "run", "-d", "--name", f"{PREFIX}-rust", "--network", NETWORK,
                "--add-host", "host.docker.internal:host-gateway", "-p", f"127.0.0.1:{PORTS['rust']}:4001"]
        for key, value in env.items():
            args += ["-e", f"{key}={value}"]
        sh(*args, RUST_IMAGE)
    else:
        env = dict(os.environ)
        env.update(backend_env("rust", f"jdbc:postgresql://127.0.0.1:{PORTS['rust-db']}/testdb",
                               f"tcp://127.0.0.1:{PORTS['artemis']}", "127.0.0.1"))
        env["SERVER_PORT"] = str(PORTS["rust"])
        workdir = tempfile.mkdtemp(prefix="backend-rs-events-")
        log = open(os.path.join(workdir, "rust.log"), "w")
        print(f"rust log: {log.name}")
        process = subprocess.Popen([RUST_BINARY], cwd=workdir, env=env, stdout=log, stderr=subprocess.STDOUT)
    for side in ("java", "rust"):
        wait_for(side, lambda s=side: http(PORTS[s], "GET", "/actuator/health/readiness")[0] == 200, 180)
    return process


def story(side, n):
    """Checkout, signed capture, cancel; returns the order id."""
    port = PORTS[side]
    admin = json.loads(http(port, "POST", "/api/v1/users/signin",
                            {"username": "admin", "password": "LocalDemoAdmin123!"})[1])["token"]
    user = {"username": f"eventuser{n}", "email": f"eventuser{n}@example.com", "password": "Event-pass-1",
            "firstName": "Event", "lastName": "Tester"}
    http(port, "POST", "/api/v1/users/signup", user)
    token = json.loads(http(port, "POST", "/api/v1/users/signin",
                            {"username": user["username"], "password": user["password"]})[1])["token"]
    status, body = http(port, "POST", "/api/v1/products",
                        {"name": f"Event Kettle {n}", "description": "A kettle", "price": 20.0, "stockQuantity": 5,
                         "category": "Kitchen", "imageUrl": "https://example.com/k.png"}, admin)
    product = json.loads(body)["id"]
    wait_for("initial stock", lambda: product in LEDGERS[side].items, 30)
    http(port, "POST", "/api/v1/cart/items", {"productId": product, "quantity": 1}, token)
    address = {"street": "Main 1", "city": "Warsaw", "state": "M", "zipCode": "00-001", "country": "Poland"}
    status, body = http(port, "POST", "/api/v1/orders", address, token)
    assert status == 201, (side, status, body)
    order = json.loads(body)["id"]
    return order, token


def pay_and_cancel(side, order, token, n):
    port = PORTS[side]
    payment = json.dumps({"requestId": f"11111111-1111-4111-8111-11111111111{n}",
                          "paymentId": f"22222222-2222-4222-8222-22222222222{n}",
                          "status": "CAPTURED", "amount": 20.0}).encode()
    stamp = int(time.time())
    signature = hmac.new(SECRET.encode(), f"{stamp}.".encode() + payment, hashlib.sha256).hexdigest()
    status, body = http(port, "POST", f"/internal/v1/orders/{order}/payment", payment,
                        headers={"X-Service-Token": "local-payment-token",
                                 "X-Payment-Signature": f"t={stamp},v1={signature}"})
    assert status == 200, (side, status, body)
    status, body = http(port, "POST", f"/api/v1/orders/{order}/cancel", None, token)
    assert status == 200, (side, status, body)


def browse(address, queue):
    # A multicast queue is browsed by its fully qualified name (address::queue).
    return sh("docker", "exec", f"{PREFIX}-artemis", "/var/lib/artemis-instance/bin/artemis", "browser",
              "--destination", f"fqqn://{address}::{queue}", "--url", "tcp://localhost:61616", "--user", "admin",
              "--password", "admin", "--message-count", "50", "--verbose", check=False)


NORMALISE = [
    (re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"), "<uuid>"),
    (re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z"), "<instant>"),
    (re.compile(r'(traceId|spanId)(\\?"): (\\?")[0-9a-f]{16,32}'), r'\1\2: \3<id>'),
    (re.compile(r"00-[0-9a-f]{32}-[0-9a-f]{16}-0[01]"), "<traceparent>"),
]
# What consumers read; the transport adds its own (__AMQ_CID and _AMQ_ROUTING_TYPE from the core
# client, NATIVE_MESSAGE_ID and JMS_AMQP_* from AMQP; PORTING.md section 9).
PROPERTIES = ("type", "eventId", "sequence", "orderId", "_AMQ_GROUP_ID", "_AMQ_DUPL_ID", "traceparent",
              "JMSCorrelationID")


def messages(address, queue):
    """Each browsed message as {body, properties} with the per-run values masked."""
    listing = browse(address, queue)
    found = []
    for body, properties in re.findall(r"browsing (\{.*?\})\n.*?TypedProperties\[(.*?)\]\]", listing, re.S):
        try:
            body = json.dumps(json.loads(body), sort_keys=True)
        except ValueError:
            pass
        pairs = dict(item.split("=", 1) for item in properties.split(", ") if "=" in item)
        picked = sorted((key, pairs[key]) for key in PROPERTIES if key in pairs)
        missing = sorted(key for key in PROPERTIES if key not in pairs)
        text = json.dumps({"body": body, "properties": picked, "missing": missing})
        for pattern, replacement in NORMALISE:
            text = pattern.sub(replacement, text)
        found.append(text)
    return found, listing


def main():
    process = start()
    try:
        orders = {}
        for side in ("java", "rust"):
            orders[side] = story(side, 1)
        for side in ("java", "rust"):
            pay_and_cancel(side, orders[side][0], orders[side][1], 1)
        for side in ("java", "rust"):
            wait_for(f"{side} published", lambda s=side: psql(
                s, "SELECT count(*) FROM domain_events WHERE published_at IS NULL").strip() == "0", 30)
            check(f"{side}: every event published",
                  psql(side, "SELECT count(*) FROM domain_events WHERE published_at IS NULL").strip() == "0")
        events = {side: psql(side, "SELECT type FROM domain_events ORDER BY sequence") for side in ("java", "rust")}
        check("same events recorded", events["java"] == events["rust"], events["rust"].replace("\n", " "))
        for queue in QUEUES:
            java, java_raw = messages(ADDRESS["java"], f"{ADDRESS['java']}.{queue}")
            rust, rust_raw = messages(ADDRESS["rust"], f"{ADDRESS['rust']}.{queue}")
            same = java == rust and len(java) > 0
            check(f"queue {queue}: {len(java)} vs {len(rust)} messages", same)
            if not same:
                for index in range(max(len(java), len(rust))):
                    left = java[index] if index < len(java) else "<none>"
                    right = rust[index] if index < len(rust) else "<none>"
                    if left != right:
                        print(f"  java[{index}]: {left}"[:1500])
                        print(f"  rust[{index}]: {right}"[:1500])
                if not java or not rust:
                    print(java_raw[-2000:])
                    print(rust_raw[-2000:])
        # The broker away: checkout keeps working, the events wait and drain afterwards.
        sh("docker", "stop", f"{PREFIX}-artemis")
        for side in ("java", "rust"):
            story(side, 2)
        time.sleep(3)
        waiting = {side: psql(side, "SELECT count(*) > 0 FROM domain_events WHERE published_at IS NULL").strip()
                   for side in ("java", "rust")}
        check("broker down: checkout works, events wait", waiting["java"] == waiting["rust"] == "t", str(waiting))
        sh("docker", "start", f"{PREFIX}-artemis")
        for side in ("java", "rust"):
            drained = wait_for(f"{side} drained", lambda s=side: psql(
                s, "SELECT count(*) FROM domain_events WHERE published_at IS NULL").strip() == "0", 90)
            check(f"{side}: backlog drained after the broker came back", drained)
    finally:
        if process:
            process.terminate()
            process.wait(timeout=20)
        if not KEEP:
            cleanup()
    same = sum(1 for _, ok in results if ok)
    print(f"\n{same}/{len(results)} checks identical")
    sys.exit(0 if same == len(results) else 1)


if __name__ == "__main__":
    main()
