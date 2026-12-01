#!/usr/bin/env python3
"""Side-by-side parity check: the Java backend v3.25.2 image and backend-rs.

Each side gets its own disposable postgres:16 on a private Docker network (containers named
backend-rs-parity-*, host ports 20100-20199). The same requests (scripts/parity/cases/*.json) go
to both, sent byte for byte with http.client (no path normalisation), and the status, the headers
listed in HEADERS and the body bytes are diffed after the allow-listed normalisations below.

  python3 scripts/parity/run.py                       # Rust = target/release/backend-rs on the host
  RUST_IMAGE=backend-rs:local python3 scripts/parity/run.py
  JAVA_IMAGE=bc90224a5839 PROFILES=local,aitesters python3 scripts/parity/run.py [--keep] [--only name]

  --schema   also compare flyway_schema_history and pg_dump --schema-only of both databases,
             then swap them (Rust on the Java database, Java on the Rust one) and require both to
             start cleanly with unchanged history, then baseline a legacy database (V1 tables,
             no history) on each side and compare again (slice 1).

  --seed     also compare the rows the start-up seeding wrote (slice 2), per profile.
  --record   after a run with no difference, write each case's accepted answer (Rust's, equal to
             Java's or an allow-listed difference) to tests/golden/<profile>.json.
  --golden   Rust only, no Java image: each case's answer is compared with its recorded one
             (tests/golden). Rust is the baseline; re-record only for a reviewed behaviour change.
  --cross    also run the slice 2 cross-checks: a shared JWT_SIGNING_KEY on both sides, tokens
             issued by one side used on the other, a Java bcrypt hash and Java refresh token rows
             used by Rust.

A case file is a JSON list of {"name", "method", "path", "headers"?, "body"?, "auth"?, "save"?,
"repeat"?, "sql"?, "db"?, "profiles"?, "totp"?, "wait"?}:
  "body"     sent as UTF-8 text;
  "auth"     a saved variable holding a JWT, sent as "Authorization: Bearer <value>";
  "save"     {"var": "jsonField"}: per side, the field of the JSON response saved as {{var}}
             (a dotted path such as "recoveryCodes.0" reaches into lists and objects);
  "totp"     {"var": {"secret": "secretVar", "step": "next" | "last" | "previous"}}: per side, the
             TOTP code of the secret saved as {{secretVar}} for the first unused step of the
             current and the next one ("next", waiting for a new period when needed), the last used step again
             ("last", a replay) or the step before the current one ("previous");
  "wait"     seconds to sleep before the case (both sides);
  "repeat"   sends the request repeat-1 extra times first (rate limits), only the last is compared;
  "sql"      statements run on both databases before the request ({{var}} substituted);
  "unordered" a JSON array compared sorted by "id" (lists in physical row order);
  "unordered_keys" a JSON object compared with sorted keys (validation ties, see section 9);
  "dedupe"   a JSON array compared as a sorted set (outbox entries);
  "exact"    the body compared byte for byte (by default JSON bodies are compared by parsed
             value: key order, layout and the text of equal numbers are not observed by any
             consumer, see PORTING.md section 9);
  "mask_delivery" email-event statuses and failure reasons masked (the random training delay);
  "sign"     [secret, offsetSeconds]: an X-Payment-Signature for the body, signed now;
  "db"       instead of a request: a query run on both databases, its rows compared;
  "profiles" the runs the case belongs to ("local", "aitesters", "local+server" (profiles local
             and server), or a variant such as "local:ratelimit"). Without it a case runs in every run without a variant.
{{var}} is substituted per side in the path, the headers, the body and "sql". Exit status 0 when
nothing differs.
"""

import decimal
import hashlib
import hmac
import http.client
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import warehouse_mock  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
JAVA_IMAGE = os.environ.get("JAVA_IMAGE", "slawekradzyminski/backend:3.25.2@sha256:"
                            "bc90224a5839472ac6a8ae4daa90fb7dbca985d8afcb8285162a6e8208ac1014")
RUST_IMAGE = os.environ.get("RUST_IMAGE")
RUST_BINARY = os.path.abspath(os.environ.get("RUST_BINARY", os.path.join(ROOT, "target", "release", "backend-rs")))
PROFILES = [p for p in os.environ.get(
    "PROFILES", "local,aitesters,local+server,local:ratelimit,local:mfaratelimit,local:emailretry").split(",") if p]
KEEP = "--keep" in sys.argv
SCHEMA = "--schema" in sys.argv
SEED = "--seed" in sys.argv
CROSS = "--cross" in sys.argv
if CROSS and "local:sharedkey" not in PROFILES:
    PROFILES.append("local:sharedkey")
ONLY = sys.argv[sys.argv.index("--only") + 1] if "--only" in sys.argv else None
# CASE_FILES=20-mfa-reset-email.json limits the run to some case files.
CASE_FILES = [f for f in os.environ.get("CASE_FILES", "").split(",") if f]
RECORD = "--record" in sys.argv
GOLDEN = "--golden" in sys.argv
if GOLDEN and (RECORD or SCHEMA or CROSS):
    raise SystemExit("--golden replays recorded answers; --record, --schema and --cross need the Java image")
# The sides a run starts: both for parity, Rust alone against the recorded answers.
SIDES = ("rust",) if GOLDEN else ("java", "rust")
GOLDEN_DIR = os.path.join(ROOT, "tests", "golden")
if GOLDEN and "PROFILES" not in os.environ:
    # Every recorded profile.
    PROFILES = []
    for file_name in sorted(os.listdir(GOLDEN_DIR)) if os.path.isdir(GOLDEN_DIR) else []:
        if file_name.endswith(".json"):
            with open(os.path.join(GOLDEN_DIR, file_name)) as handle:
                PROFILES.append(json.load(handle)["profile"])
PREFIX = "backend-rs-parity"
NETWORK = f"{PREFIX}-net"
PORTS = {"java": 20101, "rust": 20102, "rust-db": 20103, "java-db": 20104,
         "java-ledger": 20105, "rust-ledger": 20106, "ollama": 20107, "java-grpc": 20108,
         "rust-grpc": 20109}
GRPC_PROBE = os.environ.get("GRPC_PROBE", os.path.join(ROOT, "target", "debug", "examples", "grpc_probe"))
# The Ollama mock both backends stream from (slice 10).
OLLAMA_IMAGE = os.environ.get("OLLAMA_IMAGE", "slawekradzyminski/ollama-mock-rs:1.1.0@sha256:"
                              "ee7f04672ea8c4f37b871979e8647e074cdc2517152cff76cdc7fd0037135fc6")
# One deterministic warehouse-service stock ledger per side (warehouse_mock.py).
LEDGERS = {"java": warehouse_mock.Ledger(""), "rust": warehouse_mock.Ledger("")}
POSTGRES_IMAGE = "postgres:16.14-bookworm"

# Response headers compared as values. X-Request-Id is compared as "present / echoed".
HEADERS = ["Content-Type", "Allow", "Accept-Patch", "Connection", "Content-Language", "Vary",
           "X-Content-Type-Options", "X-XSS-Protection", "Cache-Control", "Pragma", "Expires",
           "X-Frame-Options", "WWW-Authenticate", "Location", "ETag", "Content-Disposition", "Access-Control-Allow-Origin",
           "Access-Control-Allow-Methods", "Access-Control-Allow-Headers", "Access-Control-Expose-Headers",
           "Access-Control-Allow-Credentials", "Access-Control-Max-Age", "Idempotent-Replayed"]

# Nondeterministic parts of bodies, replaced on both sides before the diff.
NORMALISE = [
    # Absolute URLs naming the side's own port (springdoc's generated server entry).
    (re.compile(rb"127\.0\.0\.1:2010[12]\b"), b"127.0.0.1:<port>"),
    (re.compile(rb'"timestamp" ?: ?"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z"'), b'"timestamp":"<date>"'),
    (re.compile(rb"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"), b"<uuid>"),
    # JWTs (each side signs with its own key), opaque 43-character tokens and JWK members.
    (re.compile(rb"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+"), b"<jwt>"),
    (re.compile(rb'"[A-Za-z0-9_-]{43}"'), b'"<token43>"'),
    (re.compile(rb'("n" ?: ?)"[A-Za-z0-9_-]{300,}"'), rb'\1"<modulus>"'),
    (re.compile(rb'"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z"'), b'"<instant>"'),
    # LocalDateTime values (catalog timestamps; their format is checked by the unit tests).
    (re.compile(rb'"\d{4}-\d\d-\d\dT\d\d:\d\d(:\d\d(\.\d+)?)?"'), b'"<datetime>"'),
    # MFA: QR images of random secrets (qr::tests compares PNG bytes with the Java image's),
    # Base32 secrets (also inside otpauth URIs) and recovery codes.
    (re.compile(rb"token=[A-Za-z0-9_-]{43}"), b"token=<token>"),
    # Gift card codes are random on each side.
    (re.compile(rb"(?<![0-9A-Z])GC-[A-HJKMNP-Z2-9]{4}-[A-HJKMNP-Z2-9]{4}-[A-HJKMNP-Z2-9]{4}"), b"GC-<code>"),
    (re.compile(rb"<div id='created'>[^<]*</div>"), b"<div id='created'><date></div>"),
    # Webhooks: random signing secrets and inbox tokens, signatures, attempt durations, the
    # instants inside signed payloads (escaped JSON) and the propagated trace context.
    (re.compile(rb"whsec_[A-Za-z0-9_-]{43}"), b"whsec_<secret>"),
    (re.compile(rb"(?i)inbox://[A-Za-z0-9_-]{32}"), b"inbox://<token>"),
    (re.compile(rb'"token" ?: ?"[A-Za-z0-9_-]{32}"'), b'"token":"<token>"'),
    (re.compile(rb"t=\d+,v1=[0-9a-f]{64}"), b"t=<t>,v1=<signature>"),
    (re.compile(rb'"durationMs" ?: ?\d+'), b'"durationMs":0'),
    (re.compile(rb'\\"\d{4}-\d\d-\d\dT[0-9:.]+Z\\"'), rb'\\"<instant>\\"'),
    (re.compile(rb"00-[0-9a-f]{32}-[0-9a-f]{16}-0[01]"), b"<traceparent>"),
    # Traffic records: the Host each side was called on, SockJS entropy, and the length of a
    # stored response body (Java stores the pretty-printed text; PORTING.md section 9).
    (re.compile(rb'"responseBody(Original|Stored)Length" ?: ?\d+'), rb'"responseBody\1Length":0'),
    (re.compile(rb'"Host" ?: ?\[ ?"[^"]*" ?\]'), b'"Host":["<host>"]'),
    (re.compile(rb'"entropy" ?: ?-?\d+'), b'"entropy":0'),
    # The trace and span ids of the request that wrote a feed event.
    (re.compile(rb'"(traceId|spanId)" ?: ?"[0-9a-f]{16,32}"'), rb'"\1":"<id>"'),
    (re.compile(rb"data:image/png;base64,[A-Za-z0-9+/=]+"), b"data:image/png;base64,<png>"),
    (re.compile(rb"(?<![A-Z2-7])[A-Z2-7]{32}(?![A-Z2-7])"), b"<secret>"),
    (re.compile(rb"[2-9A-HJ-NP-Z]{4}(?:-[2-9A-HJ-NP-Z]{4}){4}"), b"<recovery-code>"),
]

# Extra environment of the variant runs ("profile:variant").
VARIANTS = {
    "ratelimit": {
        "SECURITY_RATE_LIMIT_ENABLED": "true",
        "SECURITY_RATE_LIMIT_SIGNUP_IP_CAPACITY": "2",
        "SECURITY_RATE_LIMIT_SIGNIN_IP_CAPACITY": "6",
        "SECURITY_RATE_LIMIT_SIGNIN_USERNAME_CAPACITY": "3",
        "SECURITY_RATE_LIMIT_SIGNIN_IP_USERNAME_CAPACITY": "2",
        "SECURITY_RATE_LIMIT_REFRESH_IP_CAPACITY": "2",
    },
    "sharedkey": {},
    "mfaratelimit": {
        "SECURITY_RATE_LIMIT_ENABLED": "true",
        "SECURITY_RATE_LIMIT_MFA_USER_CAPACITY": "2",
        "SECURITY_RATE_LIMIT_MFA_IP_CAPACITY": "2",
        "SECURITY_RATE_LIMIT_PASSWORD_FORGOT_IDENTIFIER_CAPACITY": "2",
        "SECURITY_RATE_LIMIT_PASSWORD_RESET_IP_CAPACITY": "2",
        "SECURITY_RATE_LIMIT_EMAIL_USER_CAPACITY": "2",
    },
    "emailretry": {
        "APP_EMAIL_RETRY_INTERVAL": "PT1S",
        "APP_EMAIL_RETRY_INITIAL_DELAY": "PT1S",
    },
}
SHARED_KEY = {}

# Deliberate differences (PORTING.md section 9): case name -> reason.
ALLOWED = {
    "prod-get-decimal": "Spring's RFD Content-Disposition on a path with a dot, not read by consumers",
    "prod-get-accept-html": "Java also sends the ETag with the 406, not read by consumers",
}

results = []
failures = []


def sh(command, check=True, capture=True, env=None):
    merged = dict(os.environ)
    merged.update(env or {})
    result = subprocess.run(command, text=True, capture_output=capture, env=merged)
    if check and result.returncode != 0:
        raise SystemExit(f"command failed: {' '.join(command)}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def docker(*args, check=True):
    return sh(["docker", *args], check=check)


def cleanup():
    names = docker("ps", "-a", "--format", "{{.Names}}", check=False).split()
    for name in names:
        if name.startswith(PREFIX):
            docker("rm", "-f", "-v", name, check=False)
    docker("network", "rm", NETWORK, check=False)


def start_postgres(name, host_port=None):
    args = ["run", "-d", "--name", f"{PREFIX}-{name}", "--network", NETWORK, "--network-alias", name,
            "-e", "POSTGRES_PASSWORD=postgres", "-e", "POSTGRES_DB=testdb",
            "--tmpfs", "/var/lib/postgresql/data"]
    if host_port:
        args += ["-p", f"127.0.0.1:{host_port}:5432"]
    docker(*args, POSTGRES_IMAGE)
    for _ in range(60):
        ready = subprocess.run(["docker", "exec", f"{PREFIX}-{name}", "pg_isready", "-U", "postgres",
                                "-d", "testdb"], capture_output=True)
        if ready.returncode == 0:
            time.sleep(1)
            return
        time.sleep(0.5)
    raise SystemExit(f"{name} did not start")


def profile_env(profile, db_url):
    profile, _, variant = profile.partition(":")
    # "local+server" is SPRING_PROFILES_ACTIVE=local,server (the compatibility stack's backends).
    profile = profile.replace("+", ",")
    env = {"SPRING_PROFILES_ACTIVE": profile, "SPRING_DATASOURCE_URL": db_url,
           "SPRING_DATASOURCE_USERNAME": "postgres", "SPRING_DATASOURCE_PASSWORD": "postgres"}
    if "server" in profile.split(","):
        # As the compatibility stack runs local,server.
        env["PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE"] = "false"
    if "aitesters" in profile.split(","):
        env["LOCAL_EMAIL_OUTBOX_ACCESS_KEY"] = "parity-outbox-key"
    if "docker" in profile.split(","):
        # No seed data: the production bootstrap admin; the jms transport with no broker.
        env.update({"APP_BOOTSTRAP_ADMIN_ENABLED": "true", "APP_BOOTSTRAP_ADMIN_USERNAME": "admin",
                    "APP_BOOTSTRAP_ADMIN_PASSWORD": "LocalDemoAdmin123!",
                    "APP_BOOTSTRAP_ADMIN_EMAIL": "awesome@testing.com",
                    "SPRING_ARTEMIS_BROKER_URL": "tcp://no-broker.invalid:61616"})
    env.update(VARIANTS.get(variant, {}))
    if variant == "sharedkey":
        env["JWT_SIGNING_KEY"] = shared_key()
    return env


def shared_key():
    """A throwaway RSA-2048 PKCS#8 key, base64 with line breaks (MIME), shared by both sides."""
    if "key" not in SHARED_KEY:
        pem = sh(["openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048"])
        body = "".join(line for line in pem.splitlines() if "PRIVATE KEY" not in line)
        SHARED_KEY["key"] = "\n".join(body[i:i + 64] for i in range(0, len(body), 64))
    return SHARED_KEY["key"]


def start_java(profile, db_alias):
    require_free_port(PORTS["java"])
    env = profile_env(profile, f"jdbc:postgresql://{db_alias}:5432/testdb")
    env["WAREHOUSE_URL"] = f"http://host.docker.internal:{PORTS['java-ledger']}"
    env["OLLAMA_BASE_URL"] = "http://ollama-mock:11434"
    env["GRPC_HOST"] = "0.0.0.0"
    args = ["run", "-d", "--name", f"{PREFIX}-java", "--network", NETWORK,
            "-p", f"127.0.0.1:{PORTS['java']}:4001", "-p", f"127.0.0.1:{PORTS['java-grpc']}:9091"]
    for key, value in env.items():
        args += ["-e", f"{key}={value}"]
    docker(*args, JAVA_IMAGE)


class RustProcess:
    process = None
    log = None


def require_free_port(port):
    """Refuses to start when something already listens on `port`: a leftover backend from an
    interrupted run would otherwise answer the health check and every case in its place."""
    with socket.socket() as probe:
        if probe.connect_ex(("127.0.0.1", port)) == 0:
            raise SystemExit(f"port {port} is already in use (a leftover backend-rs from an "
                             "interrupted run?); stop it first")


def start_rust(profile, db_alias, db_host_port):
    require_free_port(PORTS["rust"])
    if RUST_IMAGE:
        env = profile_env(profile, f"jdbc:postgresql://{db_alias}:5432/testdb")
        env["WAREHOUSE_URL"] = f"http://host.docker.internal:{PORTS['rust-ledger']}"
        env["OLLAMA_BASE_URL"] = "http://ollama-mock:11434"
        env["GRPC_HOST"] = "0.0.0.0"
        args = ["run", "-d", "--name", f"{PREFIX}-rust", "--network", NETWORK,
                "-p", f"127.0.0.1:{PORTS['rust']}:4001", "-p", f"127.0.0.1:{PORTS['rust-grpc']}:9091"]
        for key, value in env.items():
            args += ["-e", f"{key}={value}"]
        docker(*args, RUST_IMAGE, "-Xmx256m")
        return
    env = dict(os.environ)
    env.update(profile_env(profile, f"jdbc:postgresql://127.0.0.1:{db_host_port}/testdb"))
    env["WAREHOUSE_URL"] = f"http://127.0.0.1:{PORTS['rust-ledger']}"
    env["OLLAMA_BASE_URL"] = f"http://127.0.0.1:{PORTS['ollama']}"
    env["SERVER_PORT"] = str(PORTS["rust"])
    env["GRPC_PORT"] = str(PORTS["rust-grpc"])
    workdir = tempfile.mkdtemp(prefix="backend-rs-parity-")
    RustProcess.log = open(os.path.join(workdir, "rust.log"), "w")
    RustProcess.process = subprocess.Popen([RUST_BINARY, "-Xmx256m"], cwd=workdir, env=env,
                                           stdout=RustProcess.log, stderr=subprocess.STDOUT)


def stop_rust():
    if RustProcess.process:
        RustProcess.process.terminate()
        RustProcess.process.wait(timeout=20)
        RustProcess.process = None
    docker("rm", "-f", f"{PREFIX}-rust", check=False)


def wait_healthy(side, seconds=120):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            # Readiness turns UP after the command-line runners (the seed data) have finished.
            status, _, _ = send(side, "GET", "/actuator/health/readiness", {}, None)
            if status == 200:
                return
        except OSError:
            pass
        time.sleep(0.5)
    raise SystemExit(f"{side} did not become healthy")


def send(side, method, path, headers, body):
    connection = http.client.HTTPConnection("127.0.0.1", PORTS[side], timeout=30)
    try:
        skip_host = any(key.lower() == "host" for key in headers)
        connection.putrequest(method, path, skip_host=skip_host, skip_accept_encoding=True)
        for key, value in headers.items():
            connection.putheader(key, value)
        data = body.encode() if body is not None else None
        if data is not None:
            connection.putheader("Content-Length", str(len(data)))
        connection.endheaders(data)
        response = connection.getresponse()
        content = response.read()
        return response.status, response.getheaders(), content
    finally:
        connection.close()


def picked_headers(raw_headers, sent_request_id):
    lower = {}
    for key, value in raw_headers:
        lower.setdefault(key.lower(), []).append(value)
    picked = {}
    for name in HEADERS:
        values = lower.get(name.lower())
        if values is not None:
            picked[name] = ", ".join(values)
    if "Allow" in picked:
        # No consumer reads the order of Spring's Allow header (PORTING.md section 9).
        picked["Allow"] = ",".join(sorted(m.strip() for m in picked["Allow"].split(",")))
    if "Location" in picked:
        # An absolute location names the side's own port (Host header of the request).
        picked["Location"] = re.sub(r"127\.0\.0\.1:\d+", "127.0.0.1:<port>", picked["Location"])
    request_ids = lower.get("x-request-id")
    if request_ids is None:
        picked["X-Request-Id"] = "<missing>"
    elif sent_request_id and request_ids == [sent_request_id]:
        picked["X-Request-Id"] = "<echoed>"
    else:
        picked["X-Request-Id"] = "<generated>"
    return picked


def latin1_repaired(value):
    if isinstance(value, str):
        try:
            return value.encode("latin-1").decode("utf-8")
        except (UnicodeEncodeError, UnicodeDecodeError):
            return value
    if isinstance(value, dict):
        return {key: latin1_repaired(item) for key, item in value.items()}
    if isinstance(value, list):
        return [latin1_repaired(item) for item in value]
    return value


def cart_items_sorted(value):
    """A cart's items come in `cart_items`' physical order (no ORDER BY on either side, PORTING.md
    section 9, list order): compared sorted by product id, also inside traffic bodies."""
    if isinstance(value, dict):
        items = value.get("items")
        if "totalItems" in value and "status" not in value and isinstance(items, list) \
                and all(isinstance(item, dict) and "productId" in item for item in items):
            items.sort(key=lambda item: item["productId"])
        for item in value.values():
            cart_items_sorted(item)
    elif isinstance(value, list):
        for item in value:
            cart_items_sorted(item)
    return value


def truncated_layout(value):
    """A traffic entry's truncated body is the start of the stored text, so it carries Java's
    pretty layout (PORTING.md section 9, JSON text layout): only that it was cut is compared."""
    if isinstance(value, dict):
        for side in ("request", "response"):
            if value.get(side + "BodyTruncated") is True and isinstance(value.get(side + "Body"), str):
                value[side + "Body"] = "<truncated>"
            elif side + "BodyTruncated" in value and side + "Body" in value:
                # Java decodes a body without a charset as ISO-8859-1 (PORTING.md section 9,
                # captured response bodies): compare the text it meant.
                value[side + "Body"] = latin1_repaired(value[side + "Body"])
        for item in value.values():
            truncated_layout(item)
    elif isinstance(value, list):
        for item in value:
            truncated_layout(item)
    return value


def comparable(body, exact):
    """What consumers observe: a JSON body by parsed value (key order, layout and the text of
    equal numbers do not matter; decimals stay exact), anything else byte for byte. Cases tagged
    "exact" keep the byte comparison (a consumer reads the text)."""
    if exact or not body:
        return body
    try:
        return ("json", cart_items_sorted(truncated_layout(json.loads(body, parse_float=decimal.Decimal))))
    except ValueError:
        pass
    if body.startswith(b"data:"):
        # Server-sent events: each event's data lines joined, then parsed (Java pretty-prints
        # them under local, Rust writes one compact line; PORTING.md section 9).
        events = []
        for block in re.split(rb"\r?\n\r?\n", body):
            lines = [line[5:] for line in re.split(rb"\r?\n", block) if line.startswith(b"data:")]
            if lines:
                try:
                    event = json.loads(b"\n".join(lines), parse_float=decimal.Decimal)
                except ValueError:
                    events.append(b"\n".join(lines))
                    continue
                # A tool result is JSON text the model reads; compare it by value too.
                message = event.get("message") if isinstance(event, dict) else None
                if isinstance(message, dict) and isinstance(message.get("content"), str):
                    try:
                        message["content"] = json.loads(message["content"], parse_float=decimal.Decimal)
                    except ValueError:
                        pass
                events.append(event)
        return ("sse", events)
    return body


def normalise(body):
    for pattern, replacement in NORMALISE:
        body = pattern.sub(replacement, body)
    return body


def canonical(value):
    """A comparable value as stored in a golden file, with the harness's equality: dict key order
    ignored, numbers by value (1, 1.0 and 1.00 alike), bytes as base64."""
    if isinstance(value, bool) or value is None or isinstance(value, str):
        return value
    if isinstance(value, (int, float, decimal.Decimal)):
        number = decimal.Decimal(str(value)) if isinstance(value, float) else decimal.Decimal(value)
        if number == number.to_integral_value():
            return {"$n": str(int(number))}
        return {"$n": format(number.normalize(), "f")}
    if isinstance(value, bytes):
        import base64
        return {"$b": base64.b64encode(value).decode()}
    if isinstance(value, dict):
        return {str(key): canonical(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [canonical(item) for item in value]
    return {"$repr": repr(value)}


# A recorded answer above this size (Swagger UI bundles, OpenAPI documents) is kept as a hash.
GOLDEN_INLINE_LIMIT = 64 * 1024


def stored(value):
    """The recorded form of an answer: its canonical value, or a hash of it when large."""
    encoded = canonical(value)
    text = json.dumps(encoded, sort_keys=True, ensure_ascii=False)
    if len(text) > GOLDEN_INLINE_LIMIT:
        return {"$sha256": hashlib.sha256(text.encode()).hexdigest(), "$size": len(text)}
    return encoded


def golden_path(profile):
    return os.path.join(GOLDEN_DIR, re.sub(r"[^A-Za-z0-9_-]", "_", profile) + ".json")


RECORDED = {}   # profile -> {key: canonical answer}
EXPECTED = {}   # profile -> {key: canonical answer} (--golden)
KEYS = {}       # profile -> {case name: times seen}, for repeated names


def case_key(profile, name):
    seen = KEYS.setdefault(profile, {})
    seen[name] = seen.get(name, 0) + 1
    return name if seen[name] == 1 else f"{name}#{seen[name]}"


MISSING = object()


def KEYS_RUN(profile):  # noqa: N802 - the keys the profile's run produced
    return [f"{name}#{n}" if n > 1 else name for name, count in KEYS.get(profile, {}).items()
            for n in range(1, count + 1)]


def judge(profile, key, seen):
    """(same, reference label, reference, actual) for one case: Java against Rust, or (--golden)
    the recorded answer against Rust. --record keeps Rust's answer."""
    actual = seen["rust"]
    if GOLDEN:
        expected = EXPECTED.get(profile, {}).get(key, MISSING)
        if expected is MISSING:
            return False, "golden", "<not recorded>", actual
        return stored(actual) == expected, "golden", expected, stored(actual)
    if RECORD:
        RECORDED.setdefault(profile, {})[key] = stored(actual)
    return seen["java"] == actual, "java", seen["java"], actual


VARS = {"java": {}, "rust": {}}
TOTP_STEPS = {"java": {}, "rust": {}}


def totp_code(secret, step):
    import base64, hashlib, hmac, struct
    key = base64.b32decode(secret + "=" * (-len(secret) % 8))
    digest = hmac.new(key, struct.pack(">Q", step), hashlib.sha1).digest()
    offset = digest[-1] & 15
    return "%06d" % ((struct.unpack(">I", digest[offset:offset + 4])[0] & 0x7FFFFFFF) % 1000000)


def set_totp(side, spec):
    for var, rule in spec.items():
        secret = str(VARS[side].get(rule["secret"], ""))
        current = int(time.time()) // 30
        last = TOTP_STEPS[side].get(rule["secret"], 0)
        kind = rule.get("step", "next")
        if kind == "next":
            # The current step, else the next one (the window accepts one step of drift); when
            # both were used, wait for the next period (replay protection).
            while last >= current + 1:
                time.sleep(30 - time.time() % 30 + 0.2)
                current = int(time.time()) // 30
            step = current if last < current else current + 1
            TOTP_STEPS[side][rule["secret"]] = step
        elif kind == "last":
            step = last
        else:
            step = current - 1
        VARS[side][var] = totp_code(secret, step) if secret else "000000"


def json_path(content, path):
    value = json.loads(content)
    for part in path.split("."):
        value = value[int(part)] if isinstance(value, list) else value[part]
    return value


def substitute(side, text):
    if text is None:
        return None
    return re.sub(r"\{\{([A-Za-z0-9_.-]+)\}\}", lambda m: str(VARS[side].get(m.group(1), "")), text)


def db_container(side):
    return f"{PREFIX}-{side}-db"


def run_db_case(profile, case):
    name = f"{profile}:{case['name']}"
    key = case_key(profile, case["name"])
    # "wait": rows written in the background (traffic flushes) may still be on their way; the
    # query is read again until the answers agree or the wait is over.
    deadline = time.time() + case.get("wait", 0)
    while True:
        seen = {side: psql(db_container(side), substitute(side, case["db"])) for side in SIDES}
        if GOLDEN:
            same, label, reference, actual = judge(profile, key, seen)
        else:
            same = seen["java"] == seen["rust"]
        if same or time.time() >= deadline:
            break
        time.sleep(0.25)
    same, label, reference, actual = judge(profile, key, seen)
    results.append((name, same))
    if same:
        print(f"same {name}: {len(seen['rust'].splitlines())} rows")
        return
    failures.append(name)
    print(f"DIFF {name}: {case['db']}")
    reference_rows = reference.splitlines() if isinstance(reference, str) else [repr(reference)]
    rust_rows = seen["rust"].splitlines()
    for index in range(max(len(reference_rows), len(rust_rows))):
        reference_row = reference_rows[index] if index < len(reference_rows) else "<none>"
        rust_row = rust_rows[index] if index < len(rust_rows) else "<none>"
        if reference_row != rust_row:
            print(f"  row {index} {label}: {reference_row}"[:1500])
            print(f"  row {index} rust: {rust_row}"[:1500])


def run_ledger_case(profile, case):
    """The requests each backend sent to its ledger since the last such case."""
    name = f"{profile}:{case['name']}"
    key = case_key(profile, case["name"])
    # Stock commands go out in the background after their commit: wait (up to 10 s) until each
    # side has none left, so a call does not land on one side of the snapshot only.
    for side in SIDES:
        for _ in range(40):
            if psql(db_container(side), "SELECT count(*) FROM stock_command_outbox "
                                        "WHERE status <> 'DONE'").strip() == "0":
                break
            time.sleep(0.25)
    seen = {}
    for side in SIDES:
        with LEDGERS[side].lock:
            seen[side] = sorted(json.dumps(entry, sort_keys=True) for entry in LEDGERS[side].log)
            LEDGERS[side].log = []
    same, label, reference, actual = judge(profile, key, seen)
    results.append((name, same))
    if same:
        print(f"same {name}: {len(seen['rust'])} ledger calls")
        return
    failures.append(name)
    print(f"DIFF {name}")
    print(f"  {label}: {reference!r}"[:3000])
    print(f"  rust: {actual!r}"[:3000])


def run_grpc_case(profile, case):
    """One gRPC call per side through the probe (examples/grpc_probe.rs): status code,
    description, response message and whether the trailers carry x-correlation-id."""
    name = f"{profile}:{case['name']}"
    key = case_key(profile, case["name"])
    if case.get("wait"):
        time.sleep(case["wait"])
    seen = {}
    for side in SIDES:
        metadata = {key: substitute(side, value) for key, value in case.get("metadata", {}).items()}
        if "auth" in case:
            metadata["authorization"] = "Bearer " + str(VARS[side].get(case["auth"], ""))
        template = case.get("request", {})
        request = substitute(side, template if isinstance(template, str) else json.dumps(template))
        args = [GRPC_PROBE, f"http://127.0.0.1:{PORTS[side + '-grpc']}", case["grpc"], request,
                json.dumps(metadata)]
        if "timeout_ms" in case:
            args.append(str(case["timeout_ms"]))
        output = subprocess.run(args, capture_output=True, check=False).stdout
        try:
            result = json.loads(normalise(output))
        except ValueError:
            result = {"probe": output.decode(errors="replace")}
        for var, field in case.get("save", {}).items():
            try:
                VARS[side][var] = json_path(output, field)
            except (ValueError, KeyError, TypeError, IndexError):
                VARS[side][var] = ""
        seen[side] = result
    same, label, reference, actual = judge(profile, key, seen)
    results.append((name, same))
    if same:
        print(f"same {name}: {seen['rust'].get('code')}")
        return
    failures.append(name)
    print(f"DIFF {name}: {case['grpc']} {case.get('request')}")
    print(f"  {label}: {reference!r}"[:2000])
    print(f"  rust: {actual!r}"[:2000])


def run_case(profile, case):
    if "grpc" in case:
        run_grpc_case(profile, case)
        return
    if "db" in case:
        run_db_case(profile, case)
        return
    if "ledger" in case:
        run_ledger_case(profile, case)
        return
    if "ledger_mode" in case:
        for side in SIDES:
            LEDGERS[side].mode = case["ledger_mode"]
        if "method" not in case:
            return
    name = f"{profile}:{case['name']}"
    key = case_key(profile, case["name"])
    seen = {}
    if case.get("wait"):
        time.sleep(case["wait"])
    for side in SIDES:
        if "totp" in case:
            set_totp(side, case["totp"])
        for statement in case.get("sql", []):
            psql(db_container(side), substitute(side, statement))
        headers = {key: substitute(side, value) for key, value in case.get("headers", {}).items()}
        if "auth" in case:
            headers["Authorization"] = "Bearer " + str(VARS[side].get(case["auth"], ""))
        path, body = substitute(side, case["path"]), substitute(side, case.get("body"))
        if "sign" in case:
            # payment-service's X-Payment-Signature over "t.body" (secret, offset seconds).
            secret, offset = case["sign"]
            stamp = int(time.time()) + offset
            digest = hmac.new(secret.encode(), f"{stamp}.{body or ''}".encode(), hashlib.sha256).hexdigest()
            headers["X-Payment-Signature"] = f"t={stamp},v1={digest}"
        for _ in range(case.get("repeat", 1) - 1):
            send(side, case["method"], path, headers, body)
        status, raw_headers, content = send(side, case["method"], path, headers, body)
        for var, field in case.get("save", {}).items():
            try:
                VARS[side][var] = json_path(content, field)
            except (ValueError, KeyError, TypeError, IndexError):
                VARS[side][var] = ""
        if case.get("mask_delivery"):
            # The training delay (10 s to 10 min, random on each side) decides when a queued
            # email is sent or fails; only the retry variant controls it.
            content = re.sub(rb'"status" ?: ?"(QUEUED|SENT_TO_SMTP_SINK|FAILED)"', b'"status":"<delivery>"', content)
            content = re.sub(rb'"failureReason" ?: ?(null|"[^"]*")', b'"failureReason":"<delivery>"', content)
        if case.get("dedupe") and status == 200:
            # The outbox may also hold the first, randomly delayed send of the same email.
            items = {json.dumps(item, sort_keys=True) for item in json.loads(content)}
            content = ("[" + ",".join(sorted(items)) + "]").encode()
        if case.get("unordered_keys") and content.startswith(b"{"):
            # Fields failing with the same message: Java's order follows Hibernate Validator's
            # hash set and changes from request to request (PORTING.md section 9).
            content = json.dumps(json.loads(content), sort_keys=True).encode()
        if case.get("sort_errors") and content.startswith(b"{"):
            # Bean Validation reports a row's violations in hash-set order.
            report = json.loads(content)
            if isinstance(report.get("errors"), list):
                report["errors"].sort(key=lambda e: (e.get("row", 0), e.get("field", ""), e.get("message", "")))
                content = json.dumps(report).encode()
        if case.get("sort_items") and status == 200:
            # A list of orders: items inside each come in the join plan's order (PORTING.md section 9).
            orders = json.loads(content)
            if isinstance(orders, dict) and isinstance(orders.get("items"), list):
                orders = {"content": [orders], "single": True}
            for order in orders if isinstance(orders, list) else orders.get("content", []):
                order.get("items", []).sort(key=lambda item: item.get("id") or item.get("productId"))
            if isinstance(orders, dict) and orders.get("single"):
                orders = orders["content"][0]
            content = json.dumps(orders).encode()
        if case.get("unordered_page") and status == 200:
            # A page of orders: ids first, unsorted (physical order on each side).
            page = json.loads(content)
            page["content"].sort(key=lambda item: item["id"])
            # Items inside an order come in the join plan's order (PORTING.md section 9).
            for order in page["content"]:
                order.get("items", []).sort(key=lambda item: item.get("id") or item.get("productId"))
            content = json.dumps(page).encode()
        if case.get("unordered") and status == 200:
            # Physical row order (no ORDER BY in Java) depends on each server's page usage.
            content = json.dumps(sorted(json.loads(content), key=lambda item: item["id"])).encode()
        seen[side] = {"status": status,
                      "headers": picked_headers(raw_headers, headers.get("X-Request-Id")),
                      "body": comparable(normalise(content), case.get("exact", False))}
    same, label, reference, actual = judge(profile, key, seen)
    results.append((name, same))
    if same:
        print(f"same {name}: {seen['rust']['status']}")
        return
    if not GOLDEN and case["name"] in ALLOWED:
        print(f"allowed {name}: {ALLOWED[case['name']]}")
        return
    failures.append(name)
    print(f"DIFF {name}: {case['method']} {case['path']}")
    # PARITY_DUMP=<dir> keeps both full answers of every difference for a closer look.
    if os.environ.get("PARITY_DUMP"):
        os.makedirs(os.environ["PARITY_DUMP"], exist_ok=True)
        file_name = re.sub(r"[^A-Za-z0-9_.-]", "_", name) + ".json"
        with open(os.path.join(os.environ["PARITY_DUMP"], file_name), "w") as out:
            json.dump({label: reference, "rust": actual}, out, indent=1, default=repr)
    if not isinstance(reference, dict):
        print(f"  {label}: {reference!r}"[:2000])
        return
    for part in ("status", "headers", "body"):
        if reference.get(part) != actual.get(part):
            print(f"  {label} {part}: {reference.get(part)!r}"[:2000])
            print(f"  rust {part}: {actual.get(part)!r}"[:2000])


def case_runs_in(case, profile):
    if "profiles" in case:
        return profile in case["profiles"]
    return ":" not in profile


# The rows the start-up seeding writes, with the columns that differ by nature (hashes, times,
# random ids, the stock dispatcher's attempts) reduced to their shape.
SEED_QUERIES = {
    "app_user": "SELECT id, username, email, first_name, last_name, left(password, 7), length(password), "
                "chat_system_prompt IS NULL, tool_system_prompt IS NULL, auth_provider, email_verified, "
                "provider_subject, token_version FROM app_user ORDER BY id",
    "user_entity_roles": "SELECT * FROM user_entity_roles ORDER BY 1, 2",
    "products": "SELECT id, category, description, image_url, name, price, stock_quantity, version, "
                "stock_ledger_version, created_at <= updated_at FROM products ORDER BY id",
    "orders": "SELECT id, city, country, state, street, zip_code, status, total_amount, username, "
              "inventory_state, subtotal_amount, discount_amount, coupon_code, fulfilment_state, "
              "refunded_amount, gift_card_code, gift_card_amount, points_redeemed, points_amount, "
              "tax_country, tax_rate, tax_amount, net_amount, reservation_expires_at, stock_reservation_id, "
              "created_at <= updated_at, updated_at > now() - interval '10 minutes' FROM orders ORDER BY id",
    "order_items": "SELECT * FROM order_items ORDER BY id",
    "cart_items": "SELECT * FROM cart_items ORDER BY id",
    "coupons": "SELECT id, code, description, type, discount_value, min_order_amount, "
               "valid_until - valid_from, date_trunc('minute', created_at - valid_from), max_redemptions, "
               "per_user_limit, redemption_count, active, version FROM coupons ORDER BY id",
    "stock_command_outbox": "SELECT id, command, product_id, initial_quantity, actor, status, "
                            "correlation_request_id, traceparent, processed_at IS NULL, length(request_id::text) "
                            "FROM stock_command_outbox ORDER BY id",
    "traffic_masking_state": "SELECT * FROM traffic_masking_state",
    "sequences": "SELECT sequencename, last_value FROM pg_sequences ORDER BY 1",
}


def compare_seed(profile):
    # The seeded INITIAL_STOCK commands go out right after start-up; wait for the first attempt.
    for _ in range(40):
        pending = [psql(db_container(side), "SELECT count(*) FROM stock_command_outbox "
                        "WHERE status = 'PENDING' AND attempts = 0").strip() for side in SIDES]
        if all(count == "0" for count in pending):
            break
        time.sleep(0.5)
    for table, query in SEED_QUERIES.items():
        run_db_case(profile, {"name": f"seed:{table}", "db": query})


def load_cases():
    cases = []
    directory = os.path.join(HERE, "cases")
    for file_name in sorted(os.listdir(directory)):
        if file_name.endswith(".json") and (not CASE_FILES or file_name in CASE_FILES):
            with open(os.path.join(directory, file_name)) as handle:
                cases.extend(json.load(handle))
    return cases


def psql(container, sql, database="testdb"):
    return docker("exec", container, "psql", "-U", "postgres", "-d", database, "-At", "-c", sql)


def history(container, database="testdb"):
    return psql(container, "SELECT installed_rank, version, description, type, script, checksum, "
                           "installed_by, success FROM flyway_schema_history ORDER BY installed_rank",
                database)


def schema_dump(container, database="testdb"):
    dump = docker("exec", container, "pg_dump", "-U", "postgres", "-d", database, "--schema-only",
                  "--no-owner", "--no-privileges")
    return "\n".join(line for line in dump.splitlines()
                     if not line.startswith("\\restrict") and not line.startswith("\\unrestrict"))


def compare_schemas(database="testdb", label=""):
    java_db, rust_db = f"{PREFIX}-java-db", f"{PREFIX}-rust-db"
    java_history, rust_history = history(java_db, database), history(rust_db, database)
    same = java_history == rust_history
    name = f"{label}flyway_schema_history"
    results.append((name, same))
    print(f"{'same' if same else 'DIFF'} {name} ({len(java_history.splitlines())} rows)")
    if not same:
        failures.append(name)
        print(f"  java:\n{java_history}\n  rust:\n{rust_history}")
    java_dump, rust_dump = schema_dump(java_db, database), schema_dump(rust_db, database)
    same = java_dump == rust_dump
    name = f"{label}pg_dump --schema-only"
    results.append((name, same))
    print(f"{'same' if same else 'DIFF'} {name} ({len(java_dump.splitlines())} lines)")
    if not same:
        failures.append(name)
        work = tempfile.mkdtemp(prefix="backend-rs-schema-")
        for side, dump in (("java", java_dump), ("rust", rust_dump)):
            with open(os.path.join(work, f"{side}.sql"), "w") as handle:
                handle.write(dump)
        print(f"  dumps in {work}")


def swap(profile):
    """Each implementation restarts on the database the other one migrated."""
    stop_rust()
    docker("rm", "-f", f"{PREFIX}-java")
    before = {db: history(f"{PREFIX}-{db}") for db in ("java-db", "rust-db")}
    start_java(profile, "rust-db")
    start_rust(profile, "java-db", PORTS["java-db"])
    for side in ("java", "rust"):
        try:
            wait_healthy(side)
            ok = True
        except SystemExit:
            ok = False
        results.append((f"hand-over:{side}", ok))
        print(f"{'same' if ok else 'DIFF'} hand-over: {side} started on the other side's database")
        if not ok:
            failures.append(f"hand-over:{side}")
    for db in ("java-db", "rust-db"):
        unchanged = history(f"{PREFIX}-{db}") == before[db]
        results.append((f"hand-over:{db} history unchanged", unchanged))
        if not unchanged:
            failures.append(f"hand-over:{db} history changed")
    java_log = docker("logs", f"{PREFIX}-java", check=False)
    if "Successfully validated 29 migrations" not in java_log:
        failures.append("hand-over:java did not validate 29 migrations")

def legacy_baseline(profile):
    """A database with V1's tables but no history (a pre-Flyway install) is baselined at 1."""
    stop_rust()
    docker("rm", "-f", f"{PREFIX}-java")
    v1 = os.path.join(ROOT, "migrations", "V1__baseline_schema.sql")
    for db in ("java-db", "rust-db"):
        psql(f"{PREFIX}-{db}", "CREATE DATABASE legacy", "postgres")
        with open(v1, "rb") as handle:
            subprocess.run(["docker", "exec", "-i", f"{PREFIX}-{db}", "psql", "-U", "postgres", "-d",
                            "legacy", "-q", "-v", "ON_ERROR_STOP=1"], stdin=handle, check=True,
                           capture_output=True)
    java_env = profile_env(profile, "jdbc:postgresql://java-db:5432/legacy")
    env["GRPC_HOST"] = "0.0.0.0"
    args = ["run", "-d", "--name", f"{PREFIX}-java", "--network", NETWORK,
            "-p", f"127.0.0.1:{PORTS['java']}:4001", "-p", f"127.0.0.1:{PORTS['java-grpc']}:9091"]
    for key, value in java_env.items():
        args += ["-e", f"{key}={value}"]
    docker(*args, JAVA_IMAGE)
    if RUST_IMAGE:
        env = profile_env(profile, "jdbc:postgresql://rust-db:5432/legacy")
        args = ["run", "-d", "--name", f"{PREFIX}-rust", "--network", NETWORK,
                "-p", f"127.0.0.1:{PORTS['rust']}:4001"]
        for key, value in env.items():
            args += ["-e", f"{key}={value}"]
        docker(*args, RUST_IMAGE)
    else:
        env = dict(os.environ)
        env.update(profile_env(profile, f"jdbc:postgresql://127.0.0.1:{PORTS['rust-db']}/legacy"))
        env["SERVER_PORT"] = str(PORTS["rust"])
        env["GRPC_PORT"] = str(PORTS["rust-grpc"])
        workdir = tempfile.mkdtemp(prefix="backend-rs-parity-")
        RustProcess.log = open(os.path.join(workdir, "rust.log"), "w")
        RustProcess.process = subprocess.Popen([RUST_BINARY], cwd=workdir, env=env,
                                               stdout=RustProcess.log, stderr=subprocess.STDOUT)
    for side in ("java", "rust"):
        wait_healthy(side)
    compare_schemas("legacy", "legacy-baseline:")


def cross_checks():
    """A JWT issued by one side works on the other with a shared key; Java's bcrypt hashes and
    refresh-token rows work in Rust."""
    def check(name, ok, detail=""):
        results.append((f"cross:{name}", ok))
        print(f"{'same' if ok else 'DIFF'} cross:{name} {detail}")
        if not ok:
            failures.append(f"cross:{name}")

    jwks = {side: send(side, "GET", "/internal/v1/jwks.json",
                       {"X-Service-Token": "local-warehouse-token"}, None)[2] for side in ("java", "rust")}
    check("jwks identical with the shared key", json.loads(jwks["java"]) == json.loads(jwks["rust"]),
          jwks["java"][:80])
    login = '{"username":"client","password":"client"}'
    for issuer, verifier in (("java", "rust"), ("rust", "java")):
        status, _, content = send(issuer, "POST", "/api/v1/users/signin",
                                  {"Content-Type": "application/json"}, login)
        token = json.loads(content)["token"]
        me = {side: send(side, "GET", "/api/v1/users/me", {"Authorization": f"Bearer {token}"}, None)
              for side in (issuer, verifier)}
        check(f"{issuer} token accepted by {verifier}",
              me[verifier][0] == 200 and json.loads(me[verifier][2]) == json.loads(me[issuer][2]), f"{me[verifier][0]}")
    # A user signed up on Java: its row and bcrypt hash copied into Rust's database.
    signup = ('{"username":"crossuser","email":"cross@example.com","password":"cross-password-1",'
              '"firstName":"Cross","lastName":"Checker"}')
    send("java", "POST", "/api/v1/users/signup", {"Content-Type": "application/json"}, signup)
    hash_ = psql(f"{PREFIX}-java-db", "SELECT password FROM app_user WHERE username = 'crossuser'").strip()
    check("java hash is $2a$12$", hash_.startswith("$2a$12$"), hash_[:7])
    psql(f"{PREFIX}-rust-db",
         "INSERT INTO app_user (email, first_name, last_name, password, username, token_version) "
         f"VALUES ('cross@example.com', 'Cross', 'Checker', '{hash_}', 'crossuser', 0)")
    psql(f"{PREFIX}-rust-db", "INSERT INTO user_entity_roles SELECT id, 1 FROM app_user WHERE username = 'crossuser'")
    status, _, content = send("rust", "POST", "/api/v1/users/signin", {"Content-Type": "application/json"},
                              '{"username":"crossuser","password":"cross-password-1"}')
    check("rust signs in with a java bcrypt hash", status == 200, str(status))
    # A refresh token issued by Java, its row copied into Rust's database.
    status, _, content = send("java", "POST", "/api/v1/users/signin", {"Content-Type": "application/json"},
                              '{"username":"crossuser","password":"cross-password-1"}')
    refresh_token = json.loads(content)["refreshToken"]
    row = psql(f"{PREFIX}-java-db", "SELECT token_hash, family_id, created_at, expires_at FROM refresh_token "
               "WHERE user_id = (SELECT id FROM app_user WHERE username = 'crossuser') ORDER BY id DESC LIMIT 1")
    token_hash, family, created, expires = row.strip().split("|")
    psql(f"{PREFIX}-rust-db",
         "INSERT INTO refresh_token (created_at, expires_at, family_id, revoked, token_hash, user_id) "
         f"SELECT '{created}', '{expires}', '{family}', false, '{token_hash}', id FROM app_user WHERE username = 'crossuser'")
    body = json.dumps({"refreshToken": refresh_token})
    status, _, content = send("rust", "POST", "/api/v1/users/refresh", {"Content-Type": "application/json"}, body)
    check("rust rotates a java refresh token", status == 200, str(status))
    status, _, content = send("rust", "POST", "/api/v1/users/refresh", {"Content-Type": "application/json"}, body)
    revoked = psql(f"{PREFIX}-rust-db", f"SELECT bool_and(revoked) FROM refresh_token WHERE family_id = '{family}'").strip()
    check("rust replay of a java refresh token revokes the family", status == 401 and revoked == "t",
          f"{status} {revoked}")


DELUX_SECRET = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
# Encryptors.delux(dev password, dev salt).encrypt(DELUX_SECRET), from Spring Security 7.1.2.
DELUX_CIPHERTEXT = ("f6d1b2520f751ecd1b114d6aef640126ee106cb81acf6ab6f8a2a80272e6ea6de85e3efb311c702412a8d0"
                    "91df73594554f1e1675a25619a6204386300e9667b")


def mfa_cross_checks():
    """Slice 3: secrets encrypted by Java (current and retired format), Java challenges and Java
    recovery codes work in Rust, and a secret encrypted by Rust works in Java."""
    def check(name, ok, detail=""):
        results.append((f"cross:{name}", ok))
        print(f"{'same' if ok else 'DIFF'} cross:{name} {detail}")
        if not ok:
            failures.append(f"cross:{name}")

    def post(side, path, body, token=None):
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        status, _, content = send(side, "POST", path, headers, json.dumps(body))
        return status, (json.loads(content) if content else None)

    def code(side, secret):
        VARS[side]["_secret"] = secret
        set_totp(side, {"_code": {"secret": "_secret"}})
        return VARS[side]["_code"]

    account = {"username": "crossmfa", "email": "crossmfa@example.com", "password": "cross-mfa-pass-1",
               "firstName": "Cross", "lastName": "Factor"}
    login = {"username": "crossmfa", "password": "cross-mfa-pass-1"}
    for side in ("java", "rust"):
        post(side, "/api/v1/users/signup", account)
    _, java_login = post("java", "/api/v1/users/signin", login)
    _, setup = post("java", "/api/v1/users/2fa/setup", {}, java_login["token"])
    TOTP_STEPS["java"].clear()
    status, confirmed = post("java", "/api/v1/users/2fa/confirm", {"code": code("java", setup["secret"])},
                             java_login["token"])
    recovery = confirmed["recoveryCodes"]
    copy_user = "(SELECT id FROM app_user WHERE username = 'crossmfa')"
    row = psql(f"{PREFIX}-java-db", "SELECT secret_ciphertext, last_accepted_time_step FROM mfa_credential "
               f"WHERE user_id = {copy_user}").strip().split("|")
    psql(f"{PREFIX}-rust-db",
         "INSERT INTO mfa_credential (confirmed_at, created_at, enabled, last_accepted_time_step, secret_ciphertext, "
         f"setup_expires_at, version, user_id) SELECT now(), now(), true, {row[1]}, '{row[0]}', now(), 1, id "
         "FROM app_user WHERE username = 'crossmfa'")
    codes = psql(f"{PREFIX}-java-db", "SELECT selector, verifier_hash FROM mfa_recovery_code WHERE credential_id = "
                 f"(SELECT id FROM mfa_credential WHERE user_id = {copy_user}) ORDER BY id")
    for line in codes.strip().splitlines():
        selector, verifier = line.split("|")
        psql(f"{PREFIX}-rust-db",
             "INSERT INTO mfa_recovery_code (created_at, selector, used_at, verifier_hash, version, credential_id) "
             f"SELECT now(), '{selector}', NULL, '{verifier}', 0, c.id FROM mfa_credential c WHERE c.user_id = {copy_user}")
    TOTP_STEPS["rust"]["_secret"] = int(row[1])
    # A Rust challenge completed with a TOTP code of the secret Java encrypted.
    _, challenge = post("rust", "/api/v1/users/signin", login)
    status, done = post("rust", "/api/v1/users/signin/2fa",
                        {"challengeToken": challenge["challengeToken"], "code": code("rust", setup["secret"])})
    check("rust decrypts a java v2 secret", status == 200 and bool(done.get("token")), str(status))
    # A challenge issued by Java, completed in Rust with a Java recovery code.
    _, java_challenge = post("java", "/api/v1/users/signin", login)
    hashed = psql(f"{PREFIX}-java-db", "SELECT token_hash, expires_at FROM mfa_challenge WHERE user_id = "
                  f"{copy_user}").strip().split("|")
    psql(f"{PREFIX}-rust-db", f"DELETE FROM mfa_challenge WHERE user_id = {copy_user}")
    psql(f"{PREFIX}-rust-db",
         "INSERT INTO mfa_challenge (consumed_at, created_at, expires_at, failed_attempts, token_hash, user_id, version) "
         f"SELECT NULL, now(), '{hashed[1]}', 0, '{hashed[0]}', id, 0 FROM app_user WHERE username = 'crossmfa'")
    status, done = post("rust", "/api/v1/users/signin/2fa",
                        {"challengeToken": java_challenge["challengeToken"], "code": recovery[0]})
    check("rust completes a java challenge with a java recovery code", status == 200, str(status))
    used = psql(f"{PREFIX}-rust-db", "SELECT count(used_at) FROM mfa_recovery_code").strip()
    check("the java recovery code is used once", used == "1", used)
    # The retired Encryptors.delux format.
    psql(f"{PREFIX}-rust-db", f"UPDATE mfa_credential SET secret_ciphertext = '{DELUX_CIPHERTEXT}', "
         f"last_accepted_time_step = NULL WHERE user_id = {copy_user}")
    TOTP_STEPS["rust"].pop("_secret", None)
    _, challenge = post("rust", "/api/v1/users/signin", login)
    status, _ = post("rust", "/api/v1/users/signin/2fa",
                     {"challengeToken": challenge["challengeToken"], "code": code("rust", DELUX_SECRET)})
    check("rust decrypts a retired-format secret", status == 200, str(status))
    # A secret Rust encrypted, used by Java.
    psql(f"{PREFIX}-rust-db", f"DELETE FROM mfa_recovery_code")
    psql(f"{PREFIX}-rust-db", f"DELETE FROM mfa_challenge")
    psql(f"{PREFIX}-rust-db", f"DELETE FROM mfa_credential")
    _, rust_login = post("rust", "/api/v1/users/signin", login)
    _, rust_setup = post("rust", "/api/v1/users/2fa/setup", {}, rust_login["token"])
    # The QR image of the Rust setup equals Java's PNG for the same otpauth URI.
    import base64
    rust_png = base64.b64decode(rust_setup["qrCodeDataUri"].split(",", 1)[1])
    status, _, java_png = send("java", "POST", "/api/v1/qr/create",
                               {"Content-Type": "application/json", "Accept": "image/png",
                                "Authorization": f"Bearer {java_login['token']}"},
                               json.dumps({"text": rust_setup["otpAuthUri"]}))
    check("rust setup QR PNG equals java's bytes", status == 200 and java_png == rust_png,
          f"{status} {len(java_png)}/{len(rust_png)} bytes")
    ciphertext = psql(f"{PREFIX}-rust-db", f"SELECT secret_ciphertext FROM mfa_credential WHERE user_id = {copy_user}").strip()
    psql(f"{PREFIX}-java-db", f"UPDATE mfa_credential SET secret_ciphertext = '{ciphertext}', "
         f"last_accepted_time_step = NULL WHERE user_id = {copy_user}")
    TOTP_STEPS["java"].clear()
    _, challenge = post("java", "/api/v1/users/signin", login)
    status, _ = post("java", "/api/v1/users/signin/2fa",
                     {"challengeToken": challenge["challengeToken"], "code": code("java", rust_setup["secret"])})
    check("java decrypts a rust secret", status == 200, str(status))


def main():
    if not RUST_IMAGE and not os.path.exists(RUST_BINARY):
        raise SystemExit(f"build the binary first (cargo build --release) or set RUST_IMAGE: {RUST_BINARY}")
    cases = [case for case in load_cases() if ONLY is None or case["name"] == ONLY]
    if GOLDEN:
        for profile in PROFILES:
            if not os.path.exists(golden_path(profile)):
                raise SystemExit(f"no recorded answers for {profile}: {golden_path(profile)} (run --record)")
            with open(golden_path(profile)) as handle:
                EXPECTED[profile] = json.load(handle)["cases"]
        # Recorded start-up seed rows are replayed as well.
        global SEED
        SEED = SEED or any(key.startswith("seed:") for answers in EXPECTED.values() for key in answers)
    for side in SIDES:
        warehouse_mock.serve(PORTS[f"{side}-ledger"], LEDGERS[side])
    try:
        for index, profile in enumerate(PROFILES):
            cleanup()
            for side in SIDES:
                LEDGERS[side].reset()
                LEDGERS[side].token = profile_env(profile, "").get("BACKEND_SERVICE_TOKEN",
                                                                    "local-backend-token" if profile.startswith("local") else "")
            docker("network", "create", NETWORK)
            docker("run", "-d", "--name", f"{PREFIX}-ollama", "--network", NETWORK, "--network-alias", "ollama-mock",
                   "-p", f"127.0.0.1:{PORTS['ollama']}:11434", OLLAMA_IMAGE)
            if "java" in SIDES:
                start_postgres("java-db", PORTS["java-db"])
            start_postgres("rust-db", PORTS["rust-db"])
            if "java" in SIDES:
                start_java(profile, "java-db")
            start_rust(profile, "rust-db", PORTS["rust-db"])
            started = time.time()
            for side in SIDES:
                wait_healthy(side)
            print(f"== profile {profile}: {' and '.join(SIDES)} healthy after {time.time() - started:.0f}s")
            VARS["java"].clear()
            VARS["rust"].clear()
            TOTP_STEPS["java"].clear()
            TOTP_STEPS["rust"].clear()
            if SEED:
                compare_seed(profile)
            for case in cases:
                if case_runs_in(case, profile):
                    run_case(profile, case)
            if GOLDEN and not ONLY and not CASE_FILES:
                # A recorded case no longer run is a deleted check: re-record to drop it.
                unrun = sorted(set(EXPECTED[profile]) - set(KEYS_RUN(profile)))
                for key in unrun:
                    results.append((f"{profile}:{key}", False))
                    failures.append(f"{profile}:{key}")
                    print(f"DIFF {profile}:{key}: recorded but not run")
            if CROSS and profile == "local:sharedkey":
                cross_checks()
                mfa_cross_checks()
            if SCHEMA and index == 0:
                compare_schemas()
                swap(profile)
                legacy_baseline(profile)
            stop_rust()
    finally:
        if RustProcess.log:
            print(f"rust log: {RustProcess.log.name}")
        if not KEEP:
            stop_rust()
            cleanup()
    same = sum(1 for _, ok in results if ok)
    print(f"\n{same}/{len(results)} checks identical" + (" to the recorded answers" if GOLDEN else ""))
    if failures:
        print("FAILED: " + ", ".join(failures))
        if RECORD:
            print("nothing recorded: the run had differences")
        sys.exit(1)
    if RECORD:
        os.makedirs(GOLDEN_DIR, exist_ok=True)
        for profile, answers in RECORDED.items():
            if ONLY or CASE_FILES:
                # A partial run updates its cases and keeps the others.
                if os.path.exists(golden_path(profile)):
                    with open(golden_path(profile)) as handle:
                        answers = {**json.load(handle)["cases"], **answers}
            with open(golden_path(profile), "w") as out:
                json.dump({"profile": profile, "java_image": JAVA_IMAGE, "cases": answers}, out,
                          indent=1, sort_keys=True, ensure_ascii=False)
                out.write("\n")
            print(f"recorded {len(answers)} answers: {os.path.relpath(golden_path(profile), ROOT)}")
    print("GOLDEN OK" if GOLDEN else "PARITY OK")


if __name__ == "__main__":
    main()
