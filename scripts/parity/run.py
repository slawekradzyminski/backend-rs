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

A case file is a JSON list of {"name", "method", "path", "headers"?, "body"?, "auth"?, "profiles"?}.
"body" is sent as UTF-8 text; "profiles" limits the case to some profiles. Exit status 0 when
nothing differs.
"""

import http.client
import json
import os
import re
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
JAVA_IMAGE = os.environ.get("JAVA_IMAGE", "bc90224a5839")
RUST_IMAGE = os.environ.get("RUST_IMAGE")
RUST_BINARY = os.environ.get("RUST_BINARY", os.path.join(ROOT, "target", "release", "backend-rs"))
PROFILES = [p for p in os.environ.get("PROFILES", "local,aitesters").split(",") if p]
KEEP = "--keep" in sys.argv
SCHEMA = "--schema" in sys.argv
ONLY = sys.argv[sys.argv.index("--only") + 1] if "--only" in sys.argv else None
PREFIX = "backend-rs-parity"
NETWORK = f"{PREFIX}-net"
PORTS = {"java": 20101, "rust": 20102, "rust-db": 20103, "java-db": 20104}
POSTGRES_IMAGE = "postgres:16.14-bookworm"

# Response headers compared as values. X-Request-Id is compared as "present / echoed".
HEADERS = ["Content-Type", "Allow", "Accept-Patch", "Connection", "Content-Language", "Vary",
           "X-Content-Type-Options", "X-XSS-Protection", "Cache-Control", "Pragma", "Expires",
           "X-Frame-Options", "WWW-Authenticate", "Location"]

# Nondeterministic parts of bodies, replaced on both sides before the diff.
NORMALISE = [
    (re.compile(rb'"timestamp" ?: ?"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z"'), b'"timestamp":"<date>"'),
    (re.compile(rb"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"), b"<uuid>"),
]

# Deliberate differences (PORTING.md section 9): case name -> reason.
ALLOWED = {}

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
    env = {"SPRING_PROFILES_ACTIVE": profile, "SPRING_DATASOURCE_URL": db_url,
           "SPRING_DATASOURCE_USERNAME": "postgres", "SPRING_DATASOURCE_PASSWORD": "postgres"}
    if profile == "aitesters":
        env["LOCAL_EMAIL_OUTBOX_ACCESS_KEY"] = "parity-outbox-key"
    return env


def start_java(profile, db_alias):
    env = profile_env(profile, f"jdbc:postgresql://{db_alias}:5432/testdb")
    args = ["run", "-d", "--name", f"{PREFIX}-java", "--network", NETWORK,
            "-p", f"127.0.0.1:{PORTS['java']}:4001"]
    for key, value in env.items():
        args += ["-e", f"{key}={value}"]
    docker(*args, JAVA_IMAGE)


class RustProcess:
    process = None
    log = None


def start_rust(profile, db_alias, db_host_port):
    if RUST_IMAGE:
        env = profile_env(profile, f"jdbc:postgresql://{db_alias}:5432/testdb")
        args = ["run", "-d", "--name", f"{PREFIX}-rust", "--network", NETWORK,
                "-p", f"127.0.0.1:{PORTS['rust']}:4001"]
        for key, value in env.items():
            args += ["-e", f"{key}={value}"]
        docker(*args, RUST_IMAGE, "-Xmx256m")
        return
    env = dict(os.environ)
    env.update(profile_env(profile, f"jdbc:postgresql://127.0.0.1:{db_host_port}/testdb"))
    env["SERVER_PORT"] = str(PORTS["rust"])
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
            status, _, _ = send(side, "GET", "/actuator/health", {}, None)
            if status == 200:
                return
        except OSError:
            pass
        time.sleep(0.5)
    raise SystemExit(f"{side} did not become healthy")


def send(side, method, path, headers, body):
    connection = http.client.HTTPConnection("127.0.0.1", PORTS[side], timeout=30)
    try:
        connection.putrequest(method, path, skip_accept_encoding=True)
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
    request_ids = lower.get("x-request-id")
    if request_ids is None:
        picked["X-Request-Id"] = "<missing>"
    elif sent_request_id and request_ids == [sent_request_id]:
        picked["X-Request-Id"] = "<echoed>"
    else:
        picked["X-Request-Id"] = "<generated>"
    return picked


def normalise(body):
    for pattern, replacement in NORMALISE:
        body = pattern.sub(replacement, body)
    return body


def run_case(profile, case):
    name = f"{profile}:{case['name']}"
    headers = dict(case.get("headers", {}))
    seen = {}
    for side in ("java", "rust"):
        status, raw_headers, content = send(side, case["method"], case["path"], headers, case.get("body"))
        seen[side] = {"status": status,
                      "headers": picked_headers(raw_headers, headers.get("X-Request-Id")),
                      "body": normalise(content)}
    java, rust = seen["java"], seen["rust"]
    same = java == rust
    results.append((name, same))
    if same:
        print(f"same {name}: {java['status']}")
        return
    if case["name"] in ALLOWED:
        print(f"allowed {name}: {ALLOWED[case['name']]}")
        return
    failures.append(name)
    print(f"DIFF {name}: {case['method']} {case['path']}")
    for key in ("status", "headers", "body"):
        if java[key] != rust[key]:
            print(f"  java {key}: {java[key]!r}"[:2000])
            print(f"  rust {key}: {rust[key]!r}"[:2000])


def load_cases():
    cases = []
    directory = os.path.join(HERE, "cases")
    for file_name in sorted(os.listdir(directory)):
        if file_name.endswith(".json"):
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
    args = ["run", "-d", "--name", f"{PREFIX}-java", "--network", NETWORK,
            "-p", f"127.0.0.1:{PORTS['java']}:4001"]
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
        workdir = tempfile.mkdtemp(prefix="backend-rs-parity-")
        RustProcess.log = open(os.path.join(workdir, "rust.log"), "w")
        RustProcess.process = subprocess.Popen([RUST_BINARY], cwd=workdir, env=env,
                                               stdout=RustProcess.log, stderr=subprocess.STDOUT)
    for side in ("java", "rust"):
        wait_healthy(side)
    compare_schemas("legacy", "legacy-baseline:")


def main():
    if not RUST_IMAGE and not os.path.exists(RUST_BINARY):
        raise SystemExit(f"build the binary first (cargo build --release) or set RUST_IMAGE: {RUST_BINARY}")
    cases = [case for case in load_cases() if ONLY is None or case["name"] == ONLY]
    try:
        for index, profile in enumerate(PROFILES):
            cleanup()
            docker("network", "create", NETWORK)
            start_postgres("java-db", PORTS["java-db"])
            start_postgres("rust-db", PORTS["rust-db"])
            start_java(profile, "java-db")
            start_rust(profile, "rust-db", PORTS["rust-db"])
            started = time.time()
            for side in ("java", "rust"):
                wait_healthy(side)
            print(f"== profile {profile}: both healthy after {time.time() - started:.0f}s")
            for case in cases:
                if "profiles" in case and profile not in case["profiles"]:
                    continue
                run_case(profile, case)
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
    print(f"\n{same}/{len(results)} checks identical")
    if failures:
        print("FAILED: " + ", ".join(failures))
        sys.exit(1)
    print("PARITY OK")


if __name__ == "__main__":
    main()
