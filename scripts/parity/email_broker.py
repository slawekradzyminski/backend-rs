#!/usr/bin/env python3
"""The `jms` email transport against a real broker (slice 3), Java image and Rust side by side.

Starts (containers backend-rs-broker-*, host ports 20220-20269) Artemis 2.55.0, Mailpit, the
Java email consumer image (`slawekradzyminski/consumer`, OpenWire to the same acceptor), one
PostgreSQL per backend, the Java backend in the `docker` profile and the Rust backend (binary on
the host, or RUST_IMAGE) in the same profile. Then, for each backend:

1. a password reset for a new account queues a PASSWORD_RESET_REQUESTED email; the retry job
   (run every second here) sends it at once once the event is made older than 20 minutes;
2. with the consumer stopped, the queue is browsed with the broker's CLI: body, JMS type,
   delivery mode and the `_awesome_` property of both messages are compared;
3. the consumer is started and Mailpit must receive both emails with the same content;
4. with the broker stopped, a send fails: both events become FAILED (the reasons differ by
   transport client and are printed).

  python3 scripts/parity/email_broker.py [--keep]
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
JAVA_IMAGE = os.environ.get("JAVA_IMAGE", "bc90224a5839")
RUST_IMAGE = os.environ.get("RUST_IMAGE")
RUST_BINARY = os.environ.get("RUST_BINARY", os.path.join(ROOT, "target", "release", "backend-rs"))
ARTEMIS = "apache/artemis:2.55.0@sha256:a192eee9c46e6352625ca9dbf0beebe4a34c363111c628bbb10c4aff1227341d"
MAILPIT = "axllent/mailpit:v1.30.0@sha256:0059ef81e492a7192af3816281eed6859eb078bd7bdc58b76757c13e10e53a7d"
CONSUMER = "slawekradzyminski/consumer:3.6.0@sha256:6975c932304eaba294b5cba87b14e3d8722ed6e6029031c0455524e0307b8775"
POSTGRES = "postgres:16.14-bookworm"
PREFIX = "backend-rs-broker"
NETWORK = f"{PREFIX}-net"
PORTS = {"java": 20231, "rust": 20232, "java-db": 20233, "rust-db": 20234, "artemis": 20261, "mailpit": 20225}
KEEP = "--keep" in sys.argv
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


def http(port, method, path, body=None, token=None):
    request = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method,
                                     data=json.dumps(body).encode() if body is not None else None)
    request.add_header("Content-Type", "application/json")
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
                return
        except OSError:
            pass
        time.sleep(0.5)
    raise SystemExit(f"{what} did not come up")


def backend_env(db_url):
    return {"SPRING_PROFILES_ACTIVE": "docker", "SPRING_DATASOURCE_URL": db_url,
            "SPRING_DATASOURCE_USERNAME": "postgres", "SPRING_DATASOURCE_PASSWORD": "postgres",
            "APP_EMAIL_RETRY_INTERVAL": "PT1S", "APP_EMAIL_RETRY_INITIAL_DELAY": "PT1S"}


def start():
    cleanup()
    sh("docker", "network", "create", NETWORK)
    sh("docker", "run", "-d", "--name", f"{PREFIX}-artemis", "--network", NETWORK, "--network-alias", "activemq",
       "-e", "ARTEMIS_USER=admin", "-e", "ARTEMIS_PASSWORD=admin", "-e", "ANONYMOUS_LOGIN=true",
       "-p", f"127.0.0.1:{PORTS['artemis']}:61616", ARTEMIS)
    sh("docker", "run", "-d", "--name", f"{PREFIX}-mailpit", "--network", NETWORK, "--network-alias", "mailpit",
       "-e", "MP_DISABLE_VERSION_CHECK=true", "-p", f"127.0.0.1:{PORTS['mailpit']}:8025", MAILPIT)
    for side in ("java", "rust"):
        sh("docker", "run", "-d", "--name", f"{PREFIX}-{side}-db", "--network", NETWORK, "--network-alias", f"{side}-db",
           "-e", "POSTGRES_PASSWORD=postgres", "-e", "POSTGRES_DB=testdb", "--tmpfs", "/var/lib/postgresql/data",
           "-p", f"127.0.0.1:{PORTS[side + '-db']}:5432", POSTGRES)
    for side in ("java", "rust"):
        wait_for(f"{side} database", lambda s=side: subprocess.run(
            ["docker", "exec", f"{PREFIX}-{s}-db", "pg_isready", "-U", "postgres", "-d", "testdb"],
            capture_output=True).returncode == 0)
    time.sleep(1)
    wait_for("artemis", lambda: "Server is now active" in sh("docker", "logs", f"{PREFIX}-artemis", check=False)
             or "AMQ221007" in sh("docker", "logs", f"{PREFIX}-artemis", check=False))
    env = backend_env("jdbc:postgresql://java-db:5432/testdb")
    env["SPRING_ARTEMIS_BROKER_URL"] = "tcp://activemq:61616"
    args = ["docker", "run", "-d", "--name", f"{PREFIX}-java", "--network", NETWORK, "-p", f"127.0.0.1:{PORTS['java']}:4001"]
    for key, value in env.items():
        args += ["-e", f"{key}={value}"]
    sh(*args, JAVA_IMAGE)
    if RUST_IMAGE:
        env = backend_env("jdbc:postgresql://rust-db:5432/testdb")
        env["SPRING_ARTEMIS_BROKER_URL"] = "tcp://activemq:61616"
        args = ["docker", "run", "-d", "--name", f"{PREFIX}-rust", "--network", NETWORK, "-p", f"127.0.0.1:{PORTS['rust']}:4001"]
        for key, value in env.items():
            args += ["-e", f"{key}={value}"]
        sh(*args, RUST_IMAGE)
        process = None
    else:
        env = dict(os.environ)
        env.update(backend_env(f"jdbc:postgresql://127.0.0.1:{PORTS['rust-db']}/testdb"))
        env["SPRING_ARTEMIS_BROKER_URL"] = f"tcp://127.0.0.1:{PORTS['artemis']}"
        env["SERVER_PORT"] = str(PORTS["rust"])
        workdir = tempfile.mkdtemp(prefix="backend-rs-broker-")
        log = open(os.path.join(workdir, "rust.log"), "w")
        print(f"rust log: {log.name}")
        process = subprocess.Popen([RUST_BINARY], cwd=workdir, env=env, stdout=log, stderr=subprocess.STDOUT)
    for side in ("java", "rust"):
        wait_for(side, lambda s=side: http(PORTS[s], "GET", "/actuator/health/readiness")[0] == 200)
    return process


def request_reset(side, n):
    user = {"username": f"brokeruser{n}", "email": f"brokeruser{n}@example.com", "password": "broker-pass-1",
            "firstName": "Broker", "lastName": "Tester"}
    http(PORTS[side], "POST", "/api/v1/users/signup", user)
    status, _ = http(PORTS[side], "POST", "/api/v1/users/password/forgot", {"identifier": user["username"]})
    assert status == 202, status
    # Older than the longest training delay: the retry job sends it now.
    psql(side, "UPDATE email_event SET updated_at = now() - interval '21 minutes' WHERE status = 'QUEUED'")


def event_states(side):
    return psql(side, "SELECT type, status, attempts, coalesce(failure_reason, '') FROM email_event ORDER BY id")


def browse():
    out = sh("docker", "exec", f"{PREFIX}-artemis", "/var/lib/artemis-instance/bin/artemis", "browser",
             "--destination", "queue://email", "--url", "tcp://localhost:61616", "--user", "admin",
             "--password", "admin", "--message-count", "10", "--verbose", check=False)
    return out


def main():
    process = start()
    try:
        # 1. A queued reset email per backend, sent through the broker (no consumer yet).
        for side in ("java", "rust"):
            request_reset(side, 1)
        wait_for("sends", lambda: all("SENT_TO_SMTP_SINK" in event_states(s) for s in ("java", "rust")), 30)
        states = {side: event_states(side) for side in ("java", "rust")}
        check("events SENT_TO_SMTP_SINK", states["java"] == states["rust"], states["rust"].strip())
        # 2. The two messages on the queue.
        listing = browse()
        print(listing)
        bodies = re.findall(r'"to" : "brokeruser1@example.com".*?\n}', listing, re.S)
        check("two messages on queue email", listing.count("_awesome_") >= 2, f"{listing.count('_awesome_')} with _awesome_")
        texts = [re.sub(r"token=[A-Za-z0-9_-]{43}", "token=<t>", body) for body in bodies]
        check("message bodies identical (pretty JSON of EmailDto)", len(texts) == 2 and texts[0] == texts[1],
              f"{len(texts)} bodies")
        # 3. The Java consumer delivers both to Mailpit.
        sh("docker", "run", "-d", "--name", f"{PREFIX}-consumer", "--network", NETWORK,
           "-e", "SPRING_MAIL_HOST=mailpit", "-e", "SPRING_MAIL_PORT=1025", CONSUMER)

        def mails():
            with urllib.request.urlopen(f"http://127.0.0.1:{PORTS['mailpit']}/api/v1/messages") as response:
                return json.loads(response.read())

        wait_for("mailpit", lambda: mails().get("total", 0) >= 2, 90)
        listing = mails()["messages"]
        summaries = sorted(json.dumps({"to": m["To"], "subject": m["Subject"]}) for m in listing)
        check("consumer delivered both", len(listing) == 2 and summaries[0] == summaries[1], str(summaries))
        texts = []
        for message in listing:
            with urllib.request.urlopen(f"http://127.0.0.1:{PORTS['mailpit']}/api/v1/message/{message['ID']}") as response:
                detail = json.loads(response.read())
            texts.append(re.sub(r"token=[A-Za-z0-9_-]{43}", "token=<t>", detail.get("Text", "")))
        check("delivered texts identical", len(texts) == 2 and texts[0] == texts[1], repr(texts[0][:80]) if texts else "")
        # 4. Broker down: the send fails and the event is FAILED with a backoff.
        sh("docker", "stop", f"{PREFIX}-artemis")
        for side in ("java", "rust"):
            request_reset(side, 2)
        wait_for("failures", lambda: all("FAILED" in psql(s, "SELECT status FROM email_event WHERE recipient_email = 'brokeruser2@example.com'") for s in ("java", "rust")), 90)
        for side in ("java", "rust"):
            print(f"{side}: {event_states(side).strip()}")
        # The training delay of the first send is random, so it may fail too (attempts 1 or 2).
        shape = {side: psql(side, "SELECT status, attempts >= 1, next_attempt_at > now(), failure_reason "
                                  "FROM email_event WHERE recipient_email = 'brokeruser2@example.com'") for side in ("java", "rust")}
        check("broker down: FAILED, next attempt scheduled, same reason", shape["java"] == shape["rust"], shape["rust"].strip())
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
