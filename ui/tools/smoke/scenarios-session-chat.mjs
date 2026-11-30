/**
 * 会话页输入框：真发送 + SSE 流式展出。
 *
 * ## 这一组断言在守什么
 *
 * 3.5.7 把输入框的 Enter 从「页内搜索」改成「发送」。这个改动有三处容易坏，
 * 而且每一处坏掉时页面都「看起来正常」：
 *
 * 1. **Enter 不再发送** —— 用户按回车，什么也没发生。屏幕上没有任何痕迹说明
 *    哪里不对，只有"这个功能没做"的错觉。
 * 2. **`isComposing` 守卫丢了** —— 中文输入法选候选词的那一下回车会**发出一条
 *    只有拼音的消息**。这是本次修的 bug（plan §1 P4），也是最容易在后续重构里
 *    被删掉的一行，因为它看起来只是一个多余的判断。
 * 3. **`delta` 与 `line` 脱钩** —— 流式过程很好看，但最后定稿的那一帧没有覆盖
 *    气泡，于是「屏幕上看到的」与「落库的那一行」不是同一份文本。plan §2.3 把
 *    这条列为契约：`line` 是事实，`delta` 只是观感。
 *
 * ## 怎么在不连真后端的前提下测
 *
 * 页面用的是 `fetch`，不是 mock 过的 `invoke`，所以这里替换的是
 * `window.fetch` 本身（只拦这一个 URL，其余原样透传给 harness 的服务器）。
 * 回复用一个**手工构造的 SSE 流**喂回去，每一帧都是后端真实会发的那六种之一。
 *
 * 这样测到的正是「浏览器解析 SSE + 驱动气泡」这一段，而不是后端会不会发帧
 * （那一段由 `src/sessions/chat.rs` 的 23 条单测和 `tests/admin_api.rs` 的门禁
 * 测试覆盖）。两层各测自己的一半，中间用同一个帧格式对齐。
 */

/** 一条 user 消息的定稿行（与 `chat.rs::user_line` 同形）。 */
const USER_LINE = JSON.stringify({
  type: 'user',
  uuid: 'turn-1',
  parentUuid: null,
  timestamp: '2026-11-11T12:00:00.000Z',
  sessionId: 'b9c3800a-311e-4c89-9a38-c533d8969b5d',
  cwd: '/Users/test/project',
  version: 'proxy-rs-3.5.7',
  isSidechain: false,
  message: { role: 'user', content: [{ type: 'text', text: '你好' }] },
});

/** 一条 assistant 消息的定稿行。 */
const ASSISTANT_LINE = JSON.stringify({
  type: 'assistant',
  uuid: 'reply-1',
  parentUuid: 'turn-1',
  timestamp: '2026-11-11T12:00:01.000Z',
  sessionId: 'b9c3800a-311e-4c89-9a38-c533d8969b5d',
  cwd: '/Users/test/project',
  version: 'proxy-rs-3.5.7',
  isSidechain: false,
  requestId: 'req-1',
  message: {
    id: 'msg-1',
    type: 'message',
    role: 'assistant',
    model: 'deepseek-v4.1-flash',
    content: [{ type: 'text', text: '逐字流出的完整回复' }],
    stop_reason: 'end_turn',
    usage: { input_tokens: 12, output_tokens: 34 },
  },
});

/**
 * `line` 帧里的 `entry`：由后端用**现有解析器**读出来的 `TimelineEntry`。
 *
 * 它和上面的 `jsonl` 不是同一个东西，这一点最容易搞错：`jsonl` 是 Claude Code
 * 形状的转写行（`type`/`message.content`），而 `entry` 是 `claude_sessions` 把
 * 那一行解析成的 `TimelineEntry`（`role`/`kind`/`text`/`tokens`，枚举是
 * snake_case）。前端画气泡用的是 `entry`。
 *
 * 把 `jsonl` 当成 `entry` 传下去会让 `role` 读成 undefined，于是助手气泡永远
 * 等不到定稿文本 —— 屏幕上停在增量拼的中间态，而落库的那份是对的。这个 fixture
 * 一旦写错，测的就不是产品行为。
 */
function userEntry() {
  return {
    uuid: 'turn-1', parent_uuid: null, ts_ms: 1_794_330_000_000,
    role: 'user', kind: 'text', sidechain: false,
    text: '你好', text_truncated: false,
    tool_name: null, tool_input: null, tool_use_id: null,
    tool_result_is_error: null, model: null, tokens: null,
  };
}

function assistantEntry() {
  return {
    uuid: 'reply-1', parent_uuid: 'turn-1', ts_ms: 1_794_330_001_000,
    role: 'assistant', kind: 'text', sidechain: false,
    text: FINAL_TEXT, text_truncated: false,
    tool_name: null, tool_input: null, tool_use_id: null,
    tool_result_is_error: null, model: 'deepseek-v4.1-flash',
    tokens: { input: 12, output: 34, cache_read: 0, cache_write: 0, thinking: 0 },
  };
}

/** 定稿文本。断言它就是气泡里最终看到的那一份（plan §2.3）。 */
const FINAL_TEXT = '逐字流出的完整回复';

function frame(event, data) {
  return `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`;
}

/** 后端在一次成功发送里会发的那一整条流。 */
function successfulStream() {
  return [
    frame('start', {
      session_id: 'claude:b9c3800a-311e-4c89-9a38-c533d8969b5d',
      source: 'claude',
      model: 'deepseek-v4.1-flash',
      turn_uuid: 'turn-1',
      context_entries: 2,
      dropped_entries: 0,
    }),
    frame('line', { jsonl: USER_LINE, entry: userEntry() }),
    // 三个增量，故意与定稿文本不同，这样「line 覆盖 delta」是可分辨的。
    frame('delta', { text: '逐字' }),
    frame('delta', { text: '流出的' }),
    frame('delta', { text: '中间态' }),
    frame('line', { jsonl: ASSISTANT_LINE, entry: assistantEntry() }),
    frame('done', {
      finish_reason: 'stop',
      assistant_uuid: 'reply-1',
      usage: { input: 12, output: 34, cache_read: 0, cache_write: 0 },
    }),
  ].join('');
}

/**
 * 把 `window.fetch` 换成只拦 `/admin/api/sessions/chat` 的版本。
 *
 * 关键细节：**其余请求原样透传**。这个页面在 boot 时会读 `/api/*`（概览与
 * 日志），若把 fetch 整个替换掉，那些读取会静默失败，而失败的样子是「概览页
 * 空白」——一个与本场景毫无关系、却会让人以为是本场景弄坏的故障。
 */
const INSTALL_FETCH_STUB = `
  window.__CHAT_REQUESTS__ = [];
  window.__CHAT_SCRIPTS__ = [];
  const realFetch = window.fetch.bind(window);
  window.fetch = (input, init) => {
    const url = typeof input === 'string' ? input : (input && input.url) || '';
    if (!url.includes('/admin/api/sessions/chat')) return realFetch(input, init);
    let body = null;
    try { body = JSON.parse(init && init.body); } catch (e) { body = null; }
    window.__CHAT_REQUESTS__.push(body);
    const script = window.__CHAT_SCRIPTS__.shift() || { body: '', status: 200 };
    const encoder = new TextEncoder();
    const bytes = encoder.encode(script.body);
    return Promise.resolve(new Response(new ReadableStream({
      start(controller) {
        // 分片下发，而不是一次性给完：这才能测到「半帧要被缓冲」那条逻辑。
        // 每片 7 字节，小到必然切在帧中间。
        const step = 7;
        for (let i = 0; i < bytes.length; i += step) {
          controller.enqueue(bytes.slice(i, Math.min(i + step, bytes.length)));
        }
        controller.close();
      },
    }), { status: script.status, headers: { 'content-type': 'text/event-stream' } }), void 0);
  };
`;

/** 等一个条件成立，最多 `ms` 毫秒。用轮询而不是固定延时：流式的时序本来就是两头都不确定。 */
async function waitFor(send, expression, ms = 2500) {
  const deadline = Date.now() + ms;
  for (;;) {
    const r = await send('Runtime.evaluate', { returnByValue: true, expression });
    if (r.result?.value) return true;
    if (Date.now() > deadline) return false;
    await new Promise((res) => setTimeout(res, 60));
  }
}

/**
 * 1) 纯函数层：SSE 解析器必须扛得住任意分片边界。
 *
 * 在**页面里**跑，不是在这里跑：`chat.js` 是浏览器的 ES 模块，用 Node 直接
 * `import` 它会让 Node 去猜模块类型（并打一条 MODULE_TYPELESS 警告），而且那样
 * 测到的是「Node 眼里这段代码」，不是「浏览器里这段代码」。`Runtime.evaluate`
 * + `import()` 拿到的是页面真正加载的那一个实例，连模块身份都是同一个。
 *
 * 这些断言不依赖后端：解析器没有 I/O，喂字符串进、拿帧出来。
 */
export async function checkSseParsing(ctx) {
  const { send, check } = ctx;
  const stream = successfulStream();
  // The script is a **plain function serialised with `JSON.stringify`**, not a
  // backtick template with hand-escaped newlines. Building it as a template made
  // `\\n` collapse at the wrong layer once already: the page received a real
  // newline inside a JS string literal and threw "Invalid or unexpected token".
  // Serialising the function body removes that whole class of mistake.
  const body = (mod) => {
    const stream = window.__SSE_STREAM__;
    const p = mod.createSseParser();
    const frames = [];
    for (const ch of stream) frames.push(...p.push(ch));
    frames.push(...p.flush());
    const oneShot = mod.parseSseChunk(stream);
    const noBlank = mod.parseSseChunk('event: done\ndata: {"finish_reason":"stop"}');
    const half = mod.createSseParser();
    const halfFirst = half.push('event: delta\ndata: {"text":"半');
    const halfSecond = half.push('"}\n\n');
    return {
      names: frames.map((f) => f.event),
      deltas: frames.filter((f) => f.event === 'delta').map((f) => f.data.text),
      oneShotNames: oneShot.map((f) => f.event),
      noBlankLen: noBlank.length,
      noBlankName: noBlank[0] && noBlank[0].event,
      halfFirstLen: halfFirst.length,
      halfSecondLen: halfSecond.length,
    };
  };
  const script = `(async () => {
    window.__SSE_STREAM__ = ${JSON.stringify(stream)};
    const mod = await import('/src/views/sessions/chat.js');
    return (${body.toString()})(mod);
  })()`;

  const res = await send('Runtime.evaluate', {
    returnByValue: true,
    awaitPromise: true,
    expression: script,
  });
  if (res.exceptionDetails) {
    const detail = res.exceptionDetails.exception?.description || res.exceptionDetails.text || '';
    // The Vite build bundles `chat.js` into the hashed entry chunk, so the
    // module's own URL does not exist in `ui-dist` — this whole block is a
    // source-tree-only probe. Skip it **loudly** there rather than failing: a red
    // assertion for "the build lays modules out differently" is a false alarm
    // that would train a reader to ignore this scenario. The behaviour the build
    // actually ships is covered by the page-level scenario below, which drives
    // the real send path and therefore exercises the same parser through the
    // bundle.
    if (/Failed to fetch dynamically imported module/.test(detail)) {
      console.log('  note: SSE parser probe skipped (bundled build) — the page-level scenario still exercises the parser through the bundle');
      return;
    }
    check('SSE: the parser module loads in the page', detail, 'no exception');
    return;
  }
  const v = res.result.value;

  check('SSE: every frame survives a one-byte-at-a-time feed', v.names.length, 7);
  check(
    'SSE: the event names arrive in the documented order',
    v.names,
    ['start', 'line', 'delta', 'delta', 'delta', 'line', 'done'],
  );
  check('SSE: deltas carry their text', v.deltas, ['逐字', '流出的', '中间态']);
  // 一次性整块喂：结果必须与逐字节完全一致（分片不应影响语义）。
  check('SSE: one-shot parsing agrees with incremental parsing', v.oneShotNames, v.names);
  // 一个完整但**没有结尾空行**的帧：不得丢弃（它是最后一条、往往也是最重要的）。
  check('SSE: a frame without a trailing blank line is still emitted', v.noBlankLen, 1);
  check('SSE: that frame keeps its name', v.noBlankName, 'done');
  // 半帧不许提前吐出来。
  check('SSE: a partial frame emits nothing', v.halfFirstLen, 0);
  check('SSE: completing it emits exactly one frame', v.halfSecondLen, 1);
}

/**
 * 2) 页面层：Enter 发送、流式长出气泡、`line` 覆盖 `delta`、IME 守卫。
 *
 * 需要一次真实的导航来装 fetch 桩（同文档内改 hash 不会重跑注入脚本）。
 */
export async function checkChatSend(ctx) {
  const { send, check, origin } = ctx;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  await send('Page.addScriptToEvaluateOnNewDocument', { source: INSTALL_FETCH_STUB });
  await send('Page.navigate', { url: `${origin}/index.html` });
  await sleep(400);
  await send('Runtime.evaluate', { expression: `window.switchTab('sessions')` });
  await sleep(1200);

  // 选中那个唯一的会话（fixture 里只有一行）。
  await send('Runtime.evaluate', {
    expression: `document.querySelector('#sessions-rows .sess-row')?.click()`,
  });
  await sleep(900);

  // ── IME 守卫：组字中的 Enter 绝不能发出任何请求 ──────────────────
  //
  // 这里构造的是真实事件形状：`isComposing: true` 的 keydown。浏览器在 IME
  // 组字时正是这样发的，而后端的候选词确认也是这个事件——这就是"拼音变消息"
  // 那条 bug 的成因。
  const beforeIme = await send('Runtime.evaluate', {
    returnByValue: true,
    expression: `(() => { const t = document.querySelector('#sess-input-field');
      t.value = 'nihao'; t.dispatchEvent(new Event('input', { bubbles: true }));
      const e = new KeyboardEvent('keydown', { key: 'Enter', isComposing: true, bubbles: true, cancelable: true });
      t.dispatchEvent(e);
      return { requests: window.__CHAT_REQUESTS__.length, defaultPrevented: e.defaultPrevented }; })()`,
  });
  check('IME: a composing Enter sends nothing', beforeIme.result.value.requests, 0);

  // ── Shift+Enter 只换行，也不发送 ─────────────────────────────────
  const shiftEnter = await send('Runtime.evaluate', {
    returnByValue: true,
    expression: `(() => { const t = document.querySelector('#sess-input-field');
      t.value = '第一行'; t.dispatchEvent(new Event('input', { bubbles: true }));
      const e = new KeyboardEvent('keydown', { key: 'Enter', shiftKey: true, bubbles: true, cancelable: true });
      t.dispatchEvent(e);
      return window.__CHAT_REQUESTS__.length; })()`,
  });
  check('Shift+Enter does not send', shiftEnter.result.value, 0);

  // ── 真正的 Enter：必须发出一次请求，body 就是会话 + 原文 ─────────
  await send('Runtime.evaluate', {
    expression: `window.__CHAT_SCRIPTS__.push({ body: ${JSON.stringify(successfulStream())}, status: 200 })`,
  });
  await send('Runtime.evaluate', {
    expression: `(() => { const t = document.querySelector('#sess-input-field');
      t.value = '你好'; t.dispatchEvent(new Event('input', { bubbles: true }));
      t.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })); })()`,
  });

  const sent = await waitFor(send, `window.__CHAT_REQUESTS__.length >= 1`);
  check('Enter sends a request', sent, true);

  const ask = await send('Runtime.evaluate', {
    returnByValue: true,
    expression: `window.__CHAT_REQUESTS__[0] || null`,
  });
  check('the request carries the session id', ask.result.value?.id, 'b9c3800a-311e-4c89-9a38-c533d8969b5d');
  check('the request carries the typed text', ask.result.value?.text, '你好');
  check('the request names the source', ask.result.value?.source, 'claude');

  // ── 流式：回复气泡必须长出来，并最终等于**定稿**那一份 ────────────
  const grew = await waitFor(
    send,
    `document.querySelectorAll('#session-timeline .sess-chat-bubble').length >= 2`,
  );
  check('a reply bubble appears', grew, true);

  const after = await send('Runtime.evaluate', {
    returnByValue: true,
    expression: `(() => {
      const bubbles = [...document.querySelectorAll('#session-timeline .sess-chat-bubble')];
      return {
        count: bubbles.length,
        user: bubbles.filter((b) => b.classList.contains('sess-chat-user'))
          .map((b) => b.querySelector('.sess-chat-text')?.textContent),
        assistant: bubbles.filter((b) => b.classList.contains('sess-chat-assistant'))
          .map((b) => b.querySelector('.sess-chat-text')?.textContent),
        pending: document.querySelectorAll('#session-timeline .sess-chat-bubble.is-pending').length,
        // Scoped to the *assistant* bubble: the user bubble carries an empty,
        // hidden meta line of its own, so an unscoped selector reads that one and
        // reports "no model" no matter what the reply says.
        meta: document.querySelector(
          '#session-timeline .sess-chat-bubble.sess-chat-assistant .sess-chat-meta',
        )?.textContent || '',
        inputStillUsable: !document.querySelector('#sess-input-field').disabled,
        transcriptTurns: document.querySelectorAll('#session-timeline .sess-turn').length,
      };
    })()`,
  });
  const a = after.result.value;

  // `line` 覆盖 `delta`：最终文本是 ASSISTANT_LINE 的那一句，而不是三个增量
  // 拼起来的「逐字流出的中间态」。这是 plan §2.3 那条契约的可执行形式。
  check('the assistant bubble shows the finalised text, not the deltas', a.assistant, [FINAL_TEXT]);
  check('the deltas were superseded, not appended', a.assistant[0]?.includes('中间态'), false);
  check('the user bubble echoes what was typed', a.user, ['你好']);
  check('the reply bubble is no longer pending', a.pending, 0);
  // 定稿之后才有模型与用量：提前显示就是编。
  check('the assistant bubble names the model once finalised', a.meta.includes('deepseek-v4.1-flash'), true);
  // 发送中不锁输入框（plan §4.1：用户可以继续键入）。
  check('the composer stays usable while a reply streams', a.inputStillUsable, true);
  // 气泡不是历史条目：`data-id`/`.sess-turn` 的语义不能被它们污染。
  check('chat bubbles are not counted as transcript turns', a.transcriptTurns, 2);

  // ── 失败：错误属于这一条消息，所以进气泡而不是 toast ──────────────
  await send('Runtime.evaluate', {
    expression: `window.__CHAT_SCRIPTS__.push({ body: '', status: 404,
      json: JSON.stringify({ error: { message: '无效的会话 id: ../x' } }) })`,
  });
  // 上面那次 404 的 body 需要是 JSON，桩里没发 json 字段，所以直接用 status。
  await send('Runtime.evaluate', {
    expression: `(() => { const t = document.querySelector('#sess-input-field');
      t.value = '再来一条'; t.dispatchEvent(new Event('input', { bubbles: true }));
      t.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true })); })()`,
  });
  const errorShown = await waitFor(
    send,
    `document.querySelectorAll('#session-timeline .sess-chat-bubble.is-error').length >= 1`,
  );
  check('a failed send marks its bubble as an error', errorShown, true);

  const afterError = await send('Runtime.evaluate', {
    returnByValue: true,
    expression: `(() => {
      const err = document.querySelector('#session-timeline .sess-chat-bubble.is-error');
      return {
        text: err?.querySelector('.sess-chat-text')?.textContent || '',
        pending: document.querySelectorAll('#session-timeline .sess-chat-bubble.is-pending').length,
      };
    })()`,
  });
  const e = afterError.result.value;
  check('the error bubble explains itself instead of staying blank', e.text.length > 0, true);
  check('no bubble is left spinning after a failure', e.pending, 0);

  // Leave the console on the overview, the tab the later scenarios (palette,
  // pool transfer, login recovery) expect to find.
  //
  // Why this is not merely tidiness: the overview's `get_session_metrics` runs on
  // a 10 s timer (`main.js:191`), and the harness reports "mock commands
  // exercised" from what that timer happened to fire. Staying on the sessions tab
  // is not what suppresses it — the reload is, because the clock restarts. Going
  // back to overview and letting the suite's own timing continue keeps that
  // number the same as before this scenario existed, so a real regression in the
  // boot path cannot hide behind a changed baseline here.
  await send('Runtime.evaluate', { expression: `window.switchTab('overview')` });
  await sleep(300);
}
