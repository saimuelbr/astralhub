// opencode transport sidecar: one persistent bun process, loopback tcp,
// length-prefixed binary frames. no logic, shaping, retries or body logging.

const MAX_FRAME = 1024 * 1024;
const BODY_CHUNK = 64 * 1024;
const MAX_CONCURRENCY = 512;
const ALLOWED_HOST = "opencode.ai";
const TOKEN = process.env.ASTRAL_BRIDGE_TOKEN || "";
const PARENT_PID = process.ppid;

const KIND = {
  HELLO: 0x01, REQ_HEAD: 0x02, REQ_BODY: 0x03, REQ_END: 0x04,
  CANCEL: 0x05, PING: 0x06, RES_HEAD: 0x10, RES_BODY: 0x11,
  RES_END: 0x12, ERROR: 0x13, PONG: 0x14,
};

if (!TOKEN) {
  console.error("ASTRAL_BRIDGE_TOKEN is required");
  process.exit(1);
}

// this sidecar only works on Bun's fetch/listen transport; refuse to run elsewhere.
if (typeof Bun === "undefined" || typeof Bun.listen !== "function") {
  console.error("opencode bridge requires the Bun runtime");
  process.exit(1);
}
console.error(`opencode bridge runtime bun ${Bun.version}`);

// single egress point so connection handling and diagnostics live in one place.
function zenFetch(url: string, init: any) {
  return fetch(url, init);
}

function u32(value: number) {
  const out = Buffer.allocUnsafe(4);
  out.writeUInt32BE(value >>> 0, 0);
  return out;
}

function frame(kind: number, payload = Buffer.alloc(0)) {
  const body = Buffer.isBuffer(payload) ? payload : Buffer.from(payload);
  if (body.length + 1 > MAX_FRAME) throw new Error("frame too large");
  return Buffer.concat([u32(body.length + 1), Buffer.from([kind]), body]);
}

function jsonFrame(kind: number, value: any) {
  return frame(kind, Buffer.from(JSON.stringify(value)));
}

function idBody(kind: number, id: number, chunk: Buffer) {
  const idBytes = Buffer.allocUnsafe(8);
  idBytes.writeBigUInt64BE(BigInt(id), 0);
  return frame(kind, Buffer.concat([idBytes, chunk]));
}

function idEnd(kind: number, id: number) {
  const idBytes = Buffer.allocUnsafe(8);
  idBytes.writeBigUInt64BE(BigInt(id), 0);
  return frame(kind, idBytes);
}

function readId(payload: Buffer) {
  if (payload.length < 8) throw new Error("missing request id");
  return Number(payload.readBigUInt64BE(0));
}

function constantEqual(left: string, right: string) {
  const a = Buffer.from(left);
  const b = Buffer.from(right);
  let diff = a.length ^ b.length;
  const len = Math.max(a.length, b.length);
  for (let i = 0; i < len; i += 1) diff |= (a[i] || 0) ^ (b[i] || 0);
  return diff === 0;
}

function allowedUrl(raw: string) {
  let parsed: URL;
  try { parsed = new URL(raw); } catch { return false; }
  if (parsed.protocol !== "https:") return false;
  const host = parsed.hostname.toLowerCase();
  return host === ALLOWED_HOST || host.endsWith("." + ALLOWED_HOST);
}

const HOP_BY_HOP = new Set([
  "connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
  "te", "trailer", "transfer-encoding", "upgrade", "content-length", "content-encoding",
]);

class FrameReader {
  buffer = Buffer.alloc(0);
  feed(chunk: Buffer) {
    this.buffer = this.buffer.length === 0 ? chunk : Buffer.concat([this.buffer, chunk]);
    const frames: { kind: number; payload: Buffer }[] = [];
    while (this.buffer.length >= 4) {
      const length = this.buffer.readUInt32BE(0);
      if (length === 0 || length > MAX_FRAME) throw new Error("invalid frame length");
      if (this.buffer.length < 4 + length) break;
      const kind = this.buffer[4];
      const payload = this.buffer.subarray(5, 4 + length);
      this.buffer = this.buffer.subarray(4 + length);
      frames.push({ kind, payload });
    }
    return frames;
  }
}

class SocketWriter {
  socket: any;
  queue: Buffer[] = [];
  waiting = false;
  closed = false;
  current: Buffer | null = null;
  currentOffset = 0;

  constructor(socket: any) {
    this.socket = socket;
  }

  send(data: Buffer) {
    if (this.closed) return Promise.reject(new Error("socket closed"));
    return new Promise<void>((resolve, reject) => {
      this.queue.push(data);
      this.waiters.push({ resolve, reject });
      this.pump();
    });
  }

  waiters: { resolve: () => void; reject: (error: Error) => void }[] = [];

  pump() {
    if (this.waiting || this.closed) return;
    while (this.queue.length > 0) {
      const data = this.current ?? this.queue[0]!;
      if (!this.current) {
        this.current = data;
        this.currentOffset = 0;
      }
      const slice = this.currentOffset === 0 ? this.current : this.current.subarray(this.currentOffset);
      let result: any;
      try {
        result = this.socket.write(slice);
      } catch (error) {
        this.fail(error as Error);
        return;
      }
      if (result === false || result === 0) {
        this.waiting = true;
        return;
      }
      if (typeof result === "number" && result < slice.length) {
        this.currentOffset += result;
        this.waiting = true;
        return;
      }
      this.queue.shift();
      this.current = null;
      this.currentOffset = 0;
      const waiter = this.waiters.shift();
      waiter?.resolve();
    }
    try { this.socket.flush?.(); } catch {}
  }

  drain() {
    this.waiting = false;
    this.pump();
  }

  close() {
    this.fail(new Error("socket closed"));
  }

  fail(error: Error) {
    this.closed = true;
    this.queue = [];
    this.current = null;
    this.currentOffset = 0;
    for (const waiter of this.waiters.splice(0)) waiter.reject(error);
  }
}

class Connection {
  socket: any;
  writer: SocketWriter;
  reader = new FrameReader();
  hello = false;
  requests = new Map<number, any>();
  closed = false;

  constructor(socket: any) {
    this.socket = socket;
    this.writer = new SocketWriter(socket);
  }

  close() {
    this.closed = true;
    this.writer.close();
    for (const request of this.requests.values()) this.abort(request, "connection_closed", false);
    this.requests.clear();
  }

  onData(chunk: Buffer) {
    let frames: { kind: number; payload: Buffer }[];
    try { frames = this.reader.feed(chunk); } catch { this.socket.end(); return; }
    for (const item of frames) this.onFrame(item.kind, item.payload);
  }

  onFrame(kind: number, payload: Buffer) {
    if (!this.hello) {
      if (kind !== KIND.HELLO) { this.socket.end(); return; }
      let hello: any;
      try { hello = JSON.parse(payload.toString("utf8")); } catch { this.socket.end(); return; }
      if (hello.v !== 1 || !constantEqual(String(hello.token || ""), TOKEN)) {
        this.socket.end();
        return;
      }
      this.hello = true;
      this.writer.send(jsonFrame(KIND.HELLO, { v: 1, ok: true, max_concurrency: MAX_CONCURRENCY })).catch(() => {});
      return;
    }
    switch (kind) {
      case KIND.REQ_HEAD: this.onHead(payload); break;
      case KIND.REQ_BODY: this.onBody(payload); break;
      case KIND.REQ_END: this.onEnd(payload); break;
      case KIND.CANCEL: this.onCancel(payload); break;
      case KIND.PING: this.writer.send(frame(KIND.PONG)).catch(() => {}); break;
      case KIND.HELLO: break;
      default: this.protocolError("unexpected frame");
    }
  }

  onHead(payload: Buffer) {
    let head: any;
    try { head = JSON.parse(payload.toString("utf8")); } catch { this.protocolError("invalid REQ_HEAD"); return; }
    if (!Number.isSafeInteger(head.id) || head.id <= 0) { this.protocolError("invalid request id"); return; }
    if (this.requests.size >= MAX_CONCURRENCY) {
      this.sendError(head.id, "bridge concurrency limit reached", "overloaded");
      return;
    }
    if (this.requests.has(head.id)) { this.sendError(head.id, "duplicate request id", "protocol"); return; }
    if (!allowedUrl(String(head.url))) { this.sendError(head.id, "url is not allowed", "forbidden_url"); return; }
    if (!["GET", "POST", "HEAD", "PUT", "PATCH", "DELETE"].includes(String(head.method).toUpperCase())) {
      this.sendError(head.id, "method is not allowed", "forbidden_method");
      return;
    }
    if (!Array.isArray(head.headers) || head.headers.length > 128) {
      this.sendError(head.id, "invalid headers", "protocol");
      return;
    }
    const bodyLen = head.body_len == null ? null : Number(head.body_len);
    if (bodyLen != null && (!Number.isSafeInteger(bodyLen) || bodyLen < 0 || bodyLen > 64 * 1024 * 1024)) {
      this.sendError(head.id, "invalid body length", "protocol");
      return;
    }
    const controller = new AbortController();
    let bodyController: ReadableStreamDefaultController<Uint8Array> | null = null;
    let bodyStream: ReadableStream<Uint8Array> | undefined;
    let buffer: Buffer[] | null = null;
    if (bodyLen != null && bodyLen > 0 && bodyLen <= 8 * 1024 * 1024) {
      // small json bodies buffer so bun sends content-length; larger ones stream.
      buffer = [];
    } else if (bodyLen != null && bodyLen > 0) {
      bodyStream = new ReadableStream<Uint8Array>({
        start(value) { bodyController = value; },
        cancel() { controller.abort("request body canceled"); },
      });
    }
    const state = {
      id: head.id, head, controller, bodyController, buffer, expected: bodyLen ?? 0, received: 0,
      ended: bodyLen == null || bodyLen === 0, started: false, responseStarted: false,
      done: false, canceled: false, timeout: null as any, headerTimeout: null as any,
    };
    this.requests.set(head.id, state);
    const timeoutMs = Math.min(Math.max(Number(head.timeout_ms) || 300000, 100), 600000);
    state.timeout = setTimeout(() => this.abort(state, "timeout", true), timeoutMs);
    // a separate header deadline keeps a silent connection from eating the whole budget.
    const headerTimeoutMs = Math.min(Math.max(Number(head.header_timeout_ms) || 120000, 100), timeoutMs);
    state.headerTimeout = setTimeout(() => {
      if (!state.responseStarted) this.abort(state, "header_timeout", true);
    }, headerTimeoutMs);
    if (state.ended) {
      state.started = true;
      void this.run(head, state, undefined);
    } else if (!buffer) {
      state.started = true;
      void this.run(head, state, bodyStream);
    }
  }

  onBody(payload: Buffer) {
    let id: number;
    try { id = readId(payload); } catch { this.protocolError("invalid REQ_BODY"); return; }
    const state = this.requests.get(id);
    if (!state || state.canceled) return;
    if (state.ended) { this.abort(state, "body_after_end", true); return; }
    const chunk = payload.subarray(8);
    if (chunk.length > BODY_CHUNK) { this.abort(state, "body_chunk_too_large", true); return; }
    state.received += chunk.length;
    if (state.received > state.expected) { this.abort(state, "body_overflow", true); return; }
    if (state.buffer) state.buffer.push(Buffer.from(chunk));
    else if (state.bodyController) state.bodyController.enqueue(new Uint8Array(chunk));
  }

  onEnd(payload: Buffer) {
    let id: number;
    try { id = readId(payload); } catch { this.protocolError("invalid REQ_END"); return; }
    const state = this.requests.get(id);
    if (!state || state.canceled) return;
    if (state.received !== state.expected) { this.abort(state, "body_underflow", true); return; }
    state.ended = true;
    if (state.bodyController) {
      try { state.bodyController.close(); } catch {}
    }
    if (state.buffer && !state.started) {
      state.started = true;
      const body = Buffer.concat(state.buffer);
      state.buffer = null;
      void this.run(state.head, state, body);
    }
  }

  onCancel(payload: Buffer) {
    let value: any;
    try { value = JSON.parse(payload.toString("utf8")); } catch { return; }
    const state = this.requests.get(Number(value.id));
    if (state) this.abort(state, "canceled", true);
  }

  abort(state: any, kind: string, sendError: boolean) {
    if (state.canceled) return;
    state.canceled = true;
    clearTimeout(state.timeout);
    clearTimeout(state.headerTimeout);
    try { state.controller.abort(kind); } catch {}
    if (state.bodyController) { try { state.bodyController.error(kind); } catch {} }
    this.requests.delete(state.id);
    if (sendError && !state.done && !this.closed) {
      this.sendError(state.id, kind, kind).catch(() => {});
    }
  }

  async run(head: any, state: any, body: Buffer | ReadableStream<Uint8Array> | undefined) {
    const headers = new Headers();
    for (const pair of head.headers) {
      if (!Array.isArray(pair) || pair.length !== 2) continue;
      const name = String(pair[0]).toLowerCase();
      if (HOP_BY_HOP.has(name)) continue;
      try { headers.append(name, String(pair[1])); } catch {}
    }
    const init: any = {
      method: String(head.method).toUpperCase(),
      headers,
      redirect: "manual",
      signal: state.controller.signal,
    };
    if (body instanceof ReadableStream) { init.body = body; init.duplex = "half"; }
    else if (body) init.body = body;
    if (head.proxy) init.proxy = String(head.proxy);
    try {
      const upstream = await zenFetch(String(head.url), init);
      clearTimeout(state.headerTimeout);
      const outHeaders: [string, string][] = [];
      for (const [name, value] of upstream.headers.entries()) {
        if (!HOP_BY_HOP.has(name.toLowerCase())) outHeaders.push([name, value]);
      }
      state.responseStarted = true;
      await this.writer.send(jsonFrame(KIND.RES_HEAD, {
        id: state.id, status: upstream.status, headers: outHeaders, has_body: upstream.body != null,
      }));
      if (upstream.body) {
        for await (const chunk of upstream.body) {
          if (state.canceled) return;
          let bytes = Buffer.from(chunk);
          for (let offset = 0; offset < bytes.length; offset += BODY_CHUNK) {
            await this.writer.send(idBody(KIND.RES_BODY, state.id, bytes.subarray(offset, offset + BODY_CHUNK)));
          }
        }
      }
      await this.writer.send(idEnd(KIND.RES_END, state.id));
      state.done = true;
    } catch (error) {
      if (state.canceled) return;
      const reason = String(state.controller.signal.reason || "");
      const aborted = state.controller.signal.aborted;
      const kind = aborted && (reason === "timeout" || reason === "header_timeout") ? "timeout" : "transport";
      const name = (error as any)?.name || "Error";
      if (!state.responseStarted) {
        this.sendError(state.id, `${name}: ${String((error as Error)?.message || error)}`, kind).catch(() => {});
      } else {
        await this.writer.send(jsonFrame(KIND.ERROR, { id: state.id, message: "stream failed", kind })).catch(() => {});
      }
      state.done = true;
    } finally {
      clearTimeout(state.timeout);
      clearTimeout(state.headerTimeout);
      if (this.requests.get(state.id) === state) this.requests.delete(state.id);
    }
  }

  sendError(id: number, message: string, kind: string) {
    return this.writer.send(jsonFrame(KIND.ERROR, { id, message: message.slice(0, 300), kind }));
  }

  protocolError(message: string) {
    this.sendError(0, message, "protocol").catch(() => {});
    this.socket.end();
  }
}

const server = Bun.listen<any>({
  hostname: "127.0.0.1",
  port: 0,
  socket: {
    open(socket: any) {
      socket.data = new Connection(socket);
    },
    data(socket: any, chunk: Buffer) {
      socket.data?.onData(chunk);
    },
    drain(socket: any) {
      socket.data?.writer.drain();
    },
    close(socket: any) {
      socket.data?.close();
    },
    error(socket: any, error: Error) {
      console.error("bridge socket error", error.message);
      socket.data?.close();
    },
  },
});

console.log("ASTRAL_BRIDGE_READY " + server.port);

const watchdog = setInterval(() => {
  if (process.ppid !== PARENT_PID) {
    console.error("bridge parent changed, exiting");
    process.exit(0);
  }
}, 1000);
watchdog.unref?.();

const shutdown = () => {
  server.stop(true);
  process.exit(0);
};
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
