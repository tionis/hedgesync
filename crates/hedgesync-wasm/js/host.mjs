/**
 * A JavaScript host for the WASM session: owns the websocket and timers,
 * feeds the session, hands out its events. The Obsidian plugin would use
 * this with its own WebSocket implementation (one that can send a cookie).
 */
const now = () => performance.now();

export class LiveSession {
  /**
   * @param {typeof import('../pkg/hedgesync_wasm.js')} wasm
   * @param {{serverUrl: string, noteId: string, cookie: string, signedIn?: boolean,
   *          ackTimeoutMs?: number, WebSocket: any}} options
   */
  constructor(wasm, options) {
    this.wasm = wasm;
    this.options = options;
    this.session = new wasm.WasmSession(JSON.stringify({
      serverUrl: options.serverUrl, noteId: options.noteId, signedIn: !!options.signedIn,
      ackTimeoutMs: options.ackTimeoutMs ?? 10000, reconnect: options.reconnect ?? true,
    }), now());
    this.ws = null;
    this.timer = null;
    this.listeners = new Set();
  }

  /** Connect and resolve once the document has loaded. */
  static open(wasm, options) {
    const live = new LiveSession(wasm, options);
    const ready = live.waitFor(e => e.type === 'ready');
    live.pump();
    return ready.then(() => live);
  }

  get text() { return this.session.text(); }
  get synchronized() { return this.session.isSynchronized(); }

  on(listener) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Resolve with the first event matching `pred`; reject on stop or timeout. */
  waitFor(pred, timeoutMs = 5000) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { off(); reject(new Error('timed out waiting for an event')); }, timeoutMs);
      const off = this.on(e => {
        if (pred(e)) { clearTimeout(timer); off(); resolve(e); }
        else if (e.type === 'stopped') { clearTimeout(timer); off(); reject(Object.assign(new Error(e.error.message), { kind: e.error.kind })); }
      });
    });
  }

  setText(text) { this.call(() => this.session.setText(text, now())); }
  merge(base, local) { return JSON.parse(this.call(() => this.session.merge(base, local, now()))); }
  replaceIfUnchanged(base, local) { return this.call(() => this.session.replaceIfUnchanged(base, local, now())); }
  /** Everyone connected, this session included (`self: true`). */
  get users() { return JSON.parse(this.session.users()); }
  /** Show others our cursor ({line, ch}, ch in UTF-16 units), or hide it (null). */
  setCursor(cursor) { this.call(() => cursor ? this.session.setCursor(cursor.line, cursor.ch) : this.session.setCursor()); }

  /** Resolve once the server acknowledged every local edit. */
  flush(timeoutMs) {
    return this.synchronized ? Promise.resolve() : this.waitFor(e => e.type === 'synchronized', timeoutMs);
  }

  stop() {
    this.session.stop();
    this.pump();
  }

  call(fn) {
    try {
      return fn();
    } catch (e) {
      const parsed = (() => { try { return JSON.parse(e.message); } catch { return null; } })();
      throw parsed ? Object.assign(new Error(parsed.message), { kind: parsed.kind }) : e;
    } finally {
      this.pump();
    }
  }

  pump() {
    for (let a = this.session.pollAction(); a !== undefined; a = this.session.pollAction()) {
      const action = JSON.parse(a);
      if (action.type === 'connect') this.connect();
      else if (action.type === 'send') this.ws?.send(action.frame);
      else if (action.type === 'close') this.dropSocket();
    }
    const events = [];
    for (let e = this.session.pollEvent(); e !== undefined; e = this.session.pollEvent()) events.push(JSON.parse(e));
    clearTimeout(this.timer);
    this.timer = null;
    const deadline = this.session.nextDeadline();
    if (deadline !== undefined) {
      this.timer = setTimeout(() => { this.session.handleTimeout(now()); this.pump(); }, Math.max(0, deadline - now()));
    }
    for (const event of events) for (const l of [...this.listeners]) l(event);
  }

  connect() {
    this.dropSocket();
    const ws = new this.options.WebSocket(this.session.socketUrl(), { headers: { cookie: this.options.cookie } });
    this.ws = ws;
    const mine = (fn) => (...args) => { if (this.ws === ws) { fn(...args); this.pump(); } };
    // The standard event API: Node's own WebSocket (which takes headers, so
    // the cookie gets through) and the ws package both have it.
    ws.addEventListener('open', mine(() => this.session.handleOpen(now())));
    ws.addEventListener('message', mine((e) => this.session.handleFrame(String(e.data), now())));
    ws.addEventListener('error', mine((e) => { this.ws = null; this.session.handleClose('transport', String(e?.message ?? e?.error?.message ?? 'connection failed'), now()); }));
    ws.addEventListener('close', mine(() => { this.ws = null; this.session.handleClose('transport', 'connection closed', now()); }));
  }

  dropSocket() {
    const ws = this.ws;
    this.ws = null;
    ws?.close();
  }
}

/**
 * Run an HTTP API call (see `apiRequest` in the WASM build) with fetch,
 * never following redirects. Rejects with an Error carrying `kind`.
 */
export async function runCall(wasm, call) {
  const spec = JSON.stringify(call);
  const request = JSON.parse(wasm.apiRequest(spec));
  const response = await fetch(request.url, {
    method: request.method, headers: request.headers, body: request.body ?? undefined, redirect: 'manual',
  });
  const headers = [];
  response.headers.forEach((value, name) => { if (name !== 'set-cookie') headers.push([name, value]); });
  for (const cookie of response.headers.getSetCookie()) headers.push(['set-cookie', cookie]);
  const body = new Uint8Array(await response.arrayBuffer());
  try {
    return JSON.parse(wasm.apiResult(spec, response.status, JSON.stringify(headers), body));
  } catch (e) {
    const parsed = (() => { try { return JSON.parse(e.message); } catch { return null; } })();
    throw parsed ? Object.assign(new Error(parsed.message), { kind: parsed.kind }) : e;
  }
}

/** An anonymous session cookie, the way HedgeDoc hands them out. */
export function anonymousCookie(wasm, serverUrl) {
  return runCall(wasm, { call: 'anonymousSession', serverUrl });
}
