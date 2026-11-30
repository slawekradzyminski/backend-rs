// The live traffic feed (slice 9) against two running backends: SockJS info, the WebSocket
// transport, STOMP CONNECT/SUBSCRIBE and the MESSAGE of a request made in the session, plus the
// refusals (no token, a foreign topic, a session bound to another user).
//
//   node scripts/parity/traffic_feed.mjs http://127.0.0.1:20281 http://127.0.0.1:20282
//
// Needs Node 22+ (global WebSocket). Prints one line per check and exits 1 when the two differ.

const [javaBase, rustBase] = process.argv.slice(2);
const STAMP = Date.now() % 100000;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function api(base, method, path, body, token, session) {
  const headers = { 'Content-Type': 'application/json' };
  if (token) headers.Authorization = `Bearer ${token}`;
  if (session) headers['X-Client-Session-Id'] = session;
  const response = await fetch(base + path, { method, headers, body: body ? JSON.stringify(body) : undefined });
  const text = await response.text();
  let json = null;
  try { json = JSON.parse(text); } catch { /* not JSON */ }
  return { status: response.status, json, text };
}

function frame(command, headers, body = '') {
  return command + '\n' + Object.entries(headers).map(([k, v]) => `${k}:${v}`).join('\n') + '\n\n' + body + '\0';
}

function parse(text) {
  const [head, ...rest] = text.split('\n\n');
  const [command, ...lines] = head.split('\n');
  const headers = Object.fromEntries(lines.map((line) => [line.slice(0, line.indexOf(':')), line.slice(line.indexOf(':') + 1)]));
  return { command, headers, body: rest.join('\n\n').replace(/\0$/, '') };
}

// Opens the SockJS WebSocket transport and runs `script` with send/next helpers.
async function session(base, script) {
  const url = base.replace('http', 'ws') + `/api/v1/ws-traffic/123/${Math.random().toString(36).slice(2)}/websocket`;
  const socket = new WebSocket(url);
  const inbox = [];
  let waiting = null;
  socket.onmessage = (event) => {
    const data = String(event.data);
    if (data === 'o' || data === 'h') { inbox.push({ sockjs: data }); }
    else if (data.startsWith('a')) { for (const f of JSON.parse(data.slice(1))) inbox.push(parse(f)); }
    else if (data.startsWith('c')) { inbox.push({ close: JSON.parse(data.slice(1)) }); }
    if (waiting) { waiting(); waiting = null; }
  };
  let closed = false;
  socket.onclose = () => { closed = true; if (waiting) { waiting(); waiting = null; } };
  await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; });
  const next = async (ms = 4000) => {
    const deadline = Date.now() + ms;
    while (!inbox.length && !closed && Date.now() < deadline) {
      await Promise.race([new Promise((resolve) => { waiting = resolve; }), sleep(100)]);
    }
    return inbox.shift() ?? (closed ? { closed: true } : { timeout: true });
  };
  const send = (f) => socket.send(JSON.stringify([f]));
  try { return await script(send, next); } finally { socket.close(); }
}

async function run(base) {
  const out = {};
  const info = await api(base, 'GET', '/api/v1/ws-traffic/info');
  out.info = { status: info.status, keys: Object.keys(info.json ?? {}).sort(), websocket: info.json?.websocket };
  const stamp = STAMP;
  for (const n of [1, 2]) {
    await api(base, 'POST', '/api/v1/users/signup', { username: `feeduser${n}${stamp}`, email: `feed${n}${stamp}@example.com`, password: 'Feed-pass-1', firstName: 'Feed', lastName: 'User' });
  }
  const t1 = (await api(base, 'POST', '/api/v1/users/signin', { username: `feeduser1${stamp}`, password: 'Feed-pass-1' })).json.token;
  const t2 = (await api(base, 'POST', '/api/v1/users/signin', { username: `feeduser2${stamp}`, password: 'Feed-pass-1' })).json.token;
  const s1 = `feed-session-${stamp}-aaaa`;
  out.live = await session(base, async (send, next) => {
    const opened = await next();
    send(frame('CONNECT', { 'accept-version': '1.2,1.1', 'heart-beat': '0,0', Authorization: `Bearer ${t1}`, 'X-Client-Session-Id': s1 }));
    const connected = await next();
    send(frame('SUBSCRIBE', { id: 'sub-0', destination: `/topic/traffic/${s1}` }));
    await sleep(300);
    await api(base, 'GET', '/api/v1/users/me', null, t1, s1);
    let message = await next(5000);
    while (message.sockjs === 'h') message = await next(5000);
    const event = message.body ? JSON.parse(message.body) : null;
    return {
      opened: opened.sockjs, connected: connected.command, version: connected.headers?.version,
      message: message.command, destination: message.headers?.destination, subscription: message.headers?.subscription,
      eventKeys: event ? Object.keys(event).sort() : null,
      event: event ? { method: event.method, path: event.path, status: event.status, session: event.clientSessionId } : null,
    };
  });
  out.noToken = await session(base, async (send, next) => {
    await next();
    send(frame('CONNECT', { 'accept-version': '1.2', 'X-Client-Session-Id': s1 }));
    const reply = await next();
    return { command: reply.command ?? Object.keys(reply)[0] };
  });
  out.foreignTopic = await session(base, async (send, next) => {
    await next();
    send(frame('CONNECT', { 'accept-version': '1.2', Authorization: `Bearer ${t1}`, 'X-Client-Session-Id': s1 }));
    await next();
    send(frame('SUBSCRIBE', { id: 'sub-0', destination: '/topic/traffic/someone-elses-session' }));
    const reply = await next();
    return { command: reply.command ?? Object.keys(reply)[0] };
  });
  out.otherUser = await session(base, async (send, next) => {
    await next();
    send(frame('CONNECT', { 'accept-version': '1.2', Authorization: `Bearer ${t2}`, 'X-Client-Session-Id': s1 }));
    await next();
    send(frame('SUBSCRIBE', { id: 'sub-0', destination: `/topic/traffic/${s1}` }));
    const reply = await next();
    return { command: reply.command ?? Object.keys(reply)[0] };
  });
  return out;
}

const results = { java: await run(javaBase), rust: await run(rustBase) };
let failed = 0;
for (const key of Object.keys(results.java)) {
  const java = JSON.stringify(results.java[key]);
  const rust = JSON.stringify(results.rust[key]);
  const same = java === rust;
  if (!same) failed++;
  console.log(`${same ? 'same' : 'DIFF'} ${key}: ${rust}${same ? '' : `\n  java: ${java}`}`);
}
console.log(`\n${Object.keys(results.java).length - failed}/${Object.keys(results.java).length} checks identical`);
process.exit(failed ? 1 : 0);
