/**
 * Chat transport for the 会话 detail pane: one POST, one SSE stream, one reply.
 *
 * ## Why `fetch` and not `invoke`, and not `EventSource`
 *
 * `core/ipc.js`'s `invoke` is request/response only: it resolves once, with a
 * parsed JSON body. A reply that arrives as a hundred `delta` frames has no
 * "once", so it cannot be expressed there — and stretching `invoke` to return a
 * stream would change the contract of every existing command.
 *
 * `EventSource` is the browser's built-in SSE client, and it is unusable here for
 * one structural reason: it only issues GET requests. The message text has to
 * travel in the request body (it is unbounded in size, and a URL is not), and the
 * endpoint is a POST. So the stream is read by hand: `fetch` + `response.body`
 * + a `ReadableStream` reader.
 *
 * ## Why the parser is a pure, separately exported function
 *
 * The only genuinely tricky part of this file is "chunk boundaries have nothing
 * to do with frame boundaries": a TCP read can split `event: delta` in half, or
 * hand over three frames at once. That logic is isolated in `createSseParser`
 * (and its one-shot wrapper `parseSseChunk`) precisely so it can be fed arbitrary
 * slices in a test without a backend, a socket or a clock. `sendMessage` below is
 * then only plumbing.
 *
 * ## Where the conversation lives
 *
 * Nowhere durable. The `line` events are appended to a module-level `Map` keyed by
 * `(source, id)` — the buffer `index.js` reads back after a repaint — and are gone
 * on reload. That is the documented design (plan §0.1 D2 / §4.3): the reply is
 * real (it is billed, it is logged), but it is not written into the user's own
 * transcript file, so a refresh loses the *display*, not the fact.
 */

/** The endpoint. One place, so a route rename is one edit (and one grep). */
export const CHAT_ENDPOINT = '/admin/api/sessions/chat';

/**
 * How long a message may be, mirroring the backend's own limit.
 *
 * Duplicated on purpose: the backend rejects longer text and the round trip to
 * learn that costs the user their whole paste. The number is the contract's
 * (§2.1), not a local preference — if one side moves, both must.
 */
export const MAX_CHAT_TEXT = 32000;

/**
 * A failure this module produced, with the two facts the view needs:
 * the HTTP status (to decide "this message" vs "this page") and whether the user
 * was the one who cancelled.
 *
 * `Error` rather than a bare string because `index.js` needs `.aborted`: a stopped
 * reply is not an error and must not be painted as one. Status `0` means "never
 * got an HTTP answer" — a network failure, an aborted connection, or a body that
 * ended mid-frame.
 */
export class ChatError extends Error {
  constructor(message, { status = 0, aborted = false, truncated = false } = {}) {
    super(message);
    this.name = 'ChatError';
    this.status = status;
    this.aborted = aborted;
    // `status 0` covers three different situations (no connection, a request that
    // never got an answer, and a stream that ended early). The caller has to tell
    // them apart to report them in the right place, so the distinction is carried
    // here rather than re-derived from the message text.
    this.truncated = truncated;
  }
}

/** `AbortController.abort()` surfaces as a DOMException, not a status. */
function isAbort(err, signal) {
  return Boolean(signal?.aborted) || err?.name === 'AbortError';
}

// ── SSE parsing ─────────────────────────────────────────────────────────────

/**
 * Declared once, outside the parser: two `RegExp` literals in a hot loop would
 * allocate on every frame, and a stream can carry thousands.
 */
const FRAME_SEPARATOR = /\r\n\r\n|\n\n|\r\r/;
const LINE_SEPARATOR = /\r\n|\n|\r/;

/**
 * Turn one frame body (`event: x\ndata: {...}`) into `{event, data, text}`.
 *
 * `data` is the parsed JSON, `text` the raw payload. An empty `data:` is not an
 * error — SSE allows comment/keep-alive frames, and a frame we do not understand
 * should be skipped by the caller, not crash the stream. A `data:` that is not
 * JSON is reported as `data: null` with `text` intact, so `sendMessage` can name
 * the offending payload in the error instead of saying "parse error".
 */
function parseFrame(block) {
  let event = 'message';
  let dataText = '';
  let id;
  let sawData = false;
  for (const line of block.split(LINE_SEPARATOR)) {
    // `:` at the start marks a comment (SSE's keep-alive), never a field.
    if (!line || line.startsWith(':')) continue;
    const colon = line.indexOf(':');
    const field = colon === -1 ? line : line.slice(0, colon);
    // Exactly one optional leading space is stripped; the rest is payload, so a
    // JSON string may legitimately start with whitespace.
    let value = colon === -1 ? '' : line.slice(colon + 1);
    if (value.startsWith(' ')) value = value.slice(1);
    if (field === 'event') event = value || 'message';
    else if (field === 'data') {
      dataText = sawData ? `${dataText}\n${value}` : value;
      sawData = true;
    } else if (field === 'id') id = value;
    // `retry:` is irrelevant to us: this client never reconnects.
  }
  let data = null;
  if (sawData) {
    try {
      data = JSON.parse(dataText);
    } catch {
      data = null;
    }
  }
  return { event, data, text: sawData ? dataText : '', ...(id === undefined ? {} : { id }) };
}

/**
 * An incremental SSE parser: push decoded text in, get whole frames out.
 *
 * The buffer is a string, not bytes: `sendMessage` decodes with
 * `TextDecoder(..., {stream: true})` first, so a multi-byte character split
 * across two network reads is already handled by the decoder. Keeping text here
 * means the tests can feed plain strings.
 *
 * `push` never throws and never loses the tail — an incomplete frame stays in the
 * buffer until the next `push` (or `flush`) completes it. That is the whole
 * reason it is stateful.
 */
export function createSseParser() {
  let buffer = '';
  return {
    /** @returns {Array<{event: string, data: any, text: string}>} whole frames */
    push(chunk) {
      buffer += String(chunk ?? '');
      const frames = [];
      for (;;) {
        const match = FRAME_SEPARATOR.exec(buffer);
        if (!match) break;
        const block = buffer.slice(0, match.index);
        buffer = buffer.slice(match.index + match[0].length);
        // A blank line between two frames yields an empty block: nothing to emit.
        if (block.trim()) frames.push(parseFrame(block));
      }
      return frames;
    },
    /**
     * Emit whatever is left, then reset.
     *
     * A well-behaved server ends every frame with a blank line, so this normally
     * returns nothing. It exists because "normally" is not a guarantee: a proxy
     * that buffers, or a connection that closes right after `event: done`, can
     * leave a complete frame with no trailing blank line. Dropping it would lose
     * the last — and most important — event of the stream.
     */
    flush() {
      const rest = buffer;
      buffer = '';
      return rest.trim() ? [parseFrame(rest)] : [];
    },
    /** Drop any partial frame. Used when a caller abandons a stream. */
    reset() {
      buffer = '';
    },
  };
}

/**
 * Parse a complete SSE body in one call.
 *
 * The pure function the smoke harness feeds fixture text to. It is deliberately
 * the same code path as the live reader (`createSseParser`), not a second
 * implementation — a test that passed here while the streaming path failed would
 * be worse than no test.
 */
export function parseSseChunk(text) {
  const parser = createSseParser();
  return [...parser.push(text), ...parser.flush()];
}

// ── The per-session message buffer (§4.3) ───────────────────────────────────

/**
 * `(source, id)` → the `entry` of every `line` event received this page-lifetime.
 *
 * The key is the pair, never the id alone: an id is only unique inside its
 * source (see the note in `index.js`), and two sources must not be able to share
 * a conversation by accident.
 *
 * Entries are inserted when the `line` frame arrives and are *not* tied to a
 * request: a reply that lands after the user has switched sessions is still a
 * message of that session, and shows up when they come back.
 */
const history = new Map();

/** A frozen empty array, so a caller cannot mutate the "nothing yet" case. */
const NO_ENTRIES = Object.freeze([]);

function historyKey(source, id) {
  return `${source || ''}\u0000${id || ''}`;
}

/**
 * The messages received for one session, oldest first.
 *
 * The array is the stored one, not a copy: it is read on every repaint, and a
 * session with 40 exchanges would otherwise be copied for a screen that only
 * reads it. Callers treat it as read-only.
 */
export function chatHistoryFor(source, id) {
  return history.get(historyKey(source, id)) || NO_ENTRIES;
}

/**
 * Record one finalized message. Returns the new length.
 *
 * Deduplicated by `uuid`: a `line` can be delivered twice (a body replayed after
 * a stalled connection, a retried request), and the same message appearing twice
 * in the transcript would read as two turns. `uuid` is unique per line by the
 * backend's construction, so it is the right key.
 */
export function appendChatEntry(source, id, entry) {
  if (!entry || typeof entry !== 'object') return 0;
  const key = historyKey(source, id);
  let list = history.get(key);
  if (!list) {
    list = [];
    history.set(key, list);
  }
  if (entry.uuid && list.some((e) => e.uuid === entry.uuid)) return list.length;
  list.push(entry);
  return list.length;
}

/** Forget one session's live messages. Used by nothing yet; exported for tests. */
export function clearChatHistory(source, id) {
  history.delete(historyKey(source, id));
}

// ── Sending ─────────────────────────────────────────────────────────────────

/**
 * A non-2xx body explains itself in `{error:{message}}` (the admin envelope);
 * anything else is reported by its status, never by a fabricated cause.
 */
async function readErrorMessage(response) {
  let text = '';
  try {
    text = await response.text();
  } catch {
    text = '';
  }
  if (text) {
    try {
      const body = JSON.parse(text);
      const message = body?.error?.message || body?.message || (typeof body?.error === 'string' ? body.error : '');
      if (message) return message;
    } catch {
      // Not JSON (a panic page, an empty proxy error): fall through to the
      // status, and append the first line so the bubble is not bare "HTTP 500".
      const firstLine = text.split(/\r?\n/).find((l) => l.trim());
      if (firstLine && firstLine.length <= 200) return `HTTP ${response.status}：${firstLine.trim()}`;
    }
  }
  return `HTTP ${response.status}`;
}

/**
 * Send one message and stream the reply back through `onEvent`.
 *
 * Resolves when the stream ended *cleanly* (a `done` or `error` frame was seen).
 * Rejects with a {@link ChatError} for everything else:
 *
 *   - non-2xx  → `status` set, message taken from the response body;
 *   - the body ends without a terminal frame → status 0, "连接中断" (a half
 *     reply painted as if it were complete is the failure mode worth naming);
 *   - the caller aborted → `aborted: true`, so the view can say "已停止" instead
 *     of inventing a failure.
 *
 * `onEvent` is called synchronously per frame, in order. It may throw to stop the
 * stream (the reader is released in `finally`), which is how the view could
 * abandon a reply without an `AbortController`.
 *
 * @param {{source?: string, id: string, text: string, model?: string,
 *          onEvent?: (frame: {event: string, data: any}) => void,
 *          signal?: AbortSignal}} opts
 */
export async function sendMessage({ source, id, text, model, onEvent, signal } = {}) {
  if (!id) throw new ChatError('缺少会话 id', { status: 400 });

  const body = { id, text: String(text ?? '') };
  // Only sent when the caller actually knows a source: the backend's default is
  // the same one a bare `#sessions/<uuid>` address means, so omitting it is a
  // statement, not an oversight.
  if (source) body.source = source;
  // `model` is optional on the wire. The view does not pass it: the model pill in
  // the footer is a report of which model served the session, not a picker, and
  // sending it would silently override the backend's own "last used" choice.
  if (model) body.model = model;

  let response;
  try {
    response = await fetch(CHAT_ENDPOINT, {
      method: 'POST',
      // The admin session cookie is the whole authentication story (§2.1); a
      // request without it is a 401, and there is no token to refresh here.
      credentials: 'same-origin',
      cache: 'no-store',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
      signal,
    });
  } catch (err) {
    if (isAbort(err, signal)) throw new ChatError('已停止生成', { status: 0, aborted: true });
    throw new ChatError(`无法连接网关：${err?.message || err}`, { status: 0 });
  }

  if (!response.ok) {
    throw new ChatError(await readErrorMessage(response), { status: response.status });
  }

  const parser = createSseParser();
  let sawTerminal = false;

  /** Hand every whole frame to the caller, in order. */
  const deliver = (frames) => {
    for (const frame of frames) {
      // No `data:` at all means a keep-alive-ish frame, not a protocol error.
      if (!frame.text) continue;
      if (frame.data === null) {
        throw new ChatError(`流式响应里有一帧不是合法 JSON：${frame.text.slice(0, 120)}`, { status: 0 });
      }
      // `done` and `error` are the two frames that end the exchange (§2.2): after
      // either, the stream is expected to close. Recording it here is what lets
      // the absence of one be reported as a truncated reply.
      if (frame.event === 'done' || frame.event === 'error') sawTerminal = true;
      onEvent?.({ event: frame.event, data: frame.data });
    }
  };

  try {
    if (!response.body) {
      // No streaming body at all (an old environment, or a fetch replacement that
      // only implements `text()`): read the whole thing and parse it as one chunk.
      // The frames are identical; only the latency of the last one changes.
      deliver(parseSseChunk(await response.text()));
    } else {
      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      try {
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          // `stream: true` keeps a multi-byte character split across two reads in
          // the decoder until it is whole — the reason this file parses text
          // rather than bytes.
          deliver(parser.push(decoder.decode(value, { stream: true })));
        }
        deliver(parser.push(decoder.decode()));
        deliver(parser.flush());
      } finally {
        // Released rather than cancelled on the normal path: the stream is
        // already done. On the throwing paths (a caller mistake, an abort) the
        // release still runs, and the server sees the disconnect either way.
        try {
          reader.releaseLock();
        } catch {
          /* already released or cancelled — nothing to do */
        }
      }
    }
  } catch (err) {
    if (isAbort(err, signal)) throw new ChatError('已停止生成', { status: 0, aborted: true });
    if (err instanceof ChatError) throw err;
    // A body that dies mid-frame surfaces as a TypeError from `reader.read()`.
    throw new ChatError(`回复流读取中断：${err?.message || err}`, { status: 0, truncated: true });
  }

  if (signal?.aborted) throw new ChatError('已停止生成', { status: 0, aborted: true });

  if (!sawTerminal) {
    // Everything arrived, in order, and then the connection just ended. Painting
    // what we have as if it were the reply is exactly the mistake this guard
    // exists to prevent: the text on screen would not be the text in the `line`
    // frame, which is the one invariant the whole feature is built on (§2.3).
    throw new ChatError('连接中断，回复可能不完整', { status: 0, truncated: true });
  }
}
