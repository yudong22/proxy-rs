/**
 * Antigravity (Google Cloud Code) login: generate a consent link, then fill the
 * account in automatically.
 *
 * Flow mirrors the WorkBuddy QR modal (`oauth-qr.js`): the backend mints a PKCE
 * consent URL and parks it under an OAuth `state`; the operator opens the link,
 * approves, and the backend's loopback listener captures the browser redirect.
 * The UI polls that pending login and paints the account the moment it lands —
 * no token pasting. Pasting the (failed-to-load) redirect URL stays available as
 * a fallback for when the loopback port was unavailable.
 *
 * The pool repaint arrives as an injected callback, matching oauth-qr.js, so
 * this module never imports the pool back (that would close a cycle).
 */

import { $, html } from '../../core/dom.js';
import { invoke } from '../../core/ipc.js';
import { openModal, closeModal } from '../../components/modal.js';
import { toast } from '../../components/toast.js';

/** Repaints the credential list; injected by credential-pool.js at init. */
let refreshPool = async () => {};

/** @param {() => Promise<void>} fn */
export function setAgPoolRefresh(fn) {
  refreshPool = fn;
}

let pollTimer = null;
let currentState = '';

function clearPolling() {
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

/** Extract `code` from a pasted redirect URL (or accept a bare code). */
function extractCode(input) {
  const t = (input || '').trim();
  if (!t) return '';
  const i = t.indexOf('code=');
  if (i === -1) return t;
  const rest = t.slice(i + 5);
  const end = rest.search(/[&#]/);
  return decodeURIComponent(end === -1 ? rest : rest.slice(0, end));
}

/** Open the Antigravity login dialog and drive it to completion. */
export async function startAntigravityLogin() {
  clearPolling();
  currentState = '';
  openModal(
    '🔗 添加 Antigravity 账号',
    html`
      <div class="wb-qr-modal">
        <p class="wb-qr-tip">
          点击下方「打开授权页」在浏览器登录 Google 并同意授权；完成后本窗口会自动回填账号，无需粘贴任何内容。
        </p>
        <div class="wb-ag-link-row">
          <input id="ag-login-url" class="log-input" readonly placeholder="正在生成授权链接…" />
          <button type="button" class="btn btn-small btn-primary" id="btn-ag-open-authorize">打开授权页</button>
          <button type="button" class="btn btn-small" id="btn-ag-copy-authorize">复制链接</button>
        </div>
        <div class="wb-qr-poll-status" id="ag-login-status">
          <span class="wb-pulse-dot"></span> 正在生成授权链接…
        </div>
        <details class="wb-ag-fallback">
          <summary>浏览器没有自动回调？（可选）</summary>
          <p class="hint">
            授权后浏览器会跳到一个打不开的 <code>localhost:51121/oauth-callback?code=…</code> 页面，
            把地址栏整条 URL 粘贴到这里即可完成。
          </p>
          <div class="wb-ag-link-row">
            <input id="ag-login-code" class="log-input" placeholder="粘贴回调 URL 或 code" />
            <button type="button" class="btn btn-small" id="btn-ag-submit-code">完成登录</button>
          </div>
        </details>
      </div>
    `,
  );

  try {
    const res = await invoke('ag_login_start', {});
    currentState = res.state;
    const urlEl = $('#ag-login-url');
    if (urlEl) urlEl.value = res.url;
    const statusEl = $('#ag-login-status');
    if (statusEl) statusEl.innerHTML = html`<span class="wb-pulse-dot"></span> 等待浏览器授权完成…`;

    // Poll every 2s. The backend reports `success` only after it has exchanged
    // the code and stored the account, so a success here means the pool already
    // has it.
    pollTimer = setInterval(async () => {
      if (!currentState) return;
      try {
        const poll = await invoke('ag_login_poll', { state: currentState });
        const el = $('#ag-login-status');
        if (poll.status === 'success') {
          clearPolling();
          currentState = '';
          if (el) el.innerHTML = html`<span class="wb-qr-status-ok">✅ 已添加 ${poll.email || poll.label || poll.id}</span>`;
          toast(`Antigravity 账号「${poll.email || poll.label}」已加入账号池`, 'ok');
          await refreshPool();
          setTimeout(() => closeModal(), 900);
        } else if (poll.status === 'failed') {
          clearPolling();
          if (el) el.innerHTML = html`<span class="wb-qr-status-err">❌ ${poll.error}</span>`;
        }
      } catch (e) {
        clearPolling();
        const el = $('#ag-login-status');
        if (el) el.innerHTML = html`<span class="wb-qr-status-err">轮询失败: ${e}</span>`;
      }
    }, 2000);
  } catch (e) {
    const statusEl = $('#ag-login-status');
    if (statusEl) statusEl.innerHTML = html`<span class="wb-qr-status-err">生成授权链接失败: ${e}</span>`;
  }

  $('#btn-ag-open-authorize')?.addEventListener('click', () => {
    const url = $('#ag-login-url')?.value;
    if (url) window.open(url, '_blank', 'noopener');
  });
  $('#btn-ag-copy-authorize')?.addEventListener('click', async () => {
    const url = $('#ag-login-url')?.value;
    if (!url) return;
    try {
      await navigator.clipboard.writeText(url);
      toast('授权链接已复制');
    } catch {
      toast('复制失败，请手动选中复制', 'error');
    }
  });
  $('#btn-ag-submit-code')?.addEventListener('click', async () => {
    const code = extractCode($('#ag-login-code')?.value);
    if (!code) {
      toast('请先粘贴回调 URL 或 code', 'error');
      return;
    }
    if (!currentState) {
      toast('授权会话已结束，请重新生成链接', 'error');
      return;
    }
    try {
      const poll = await invoke('ag_login_poll', { state: currentState, code });
      const el = $('#ag-login-status');
      if (poll.status === 'success') {
        clearPolling();
        currentState = '';
        if (el) el.innerHTML = html`<span class="wb-qr-status-ok">✅ 已添加 ${poll.email || poll.label || poll.id}</span>`;
        toast('Antigravity 账号已加入账号池', 'ok');
        await refreshPool();
        setTimeout(() => closeModal(), 900);
      } else if (poll.status === 'failed') {
        if (el) el.innerHTML = html`<span class="wb-qr-status-err">❌ ${poll.error}</span>`;
      }
    } catch (e) {
      toast(`完成登录失败: ${e}`, 'error');
    }
  });
}
