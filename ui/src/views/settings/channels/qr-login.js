/**
 * Doubao scan-QR login dialog.
 *
 * Mirrors the WorkBuddy OAuth QR flow (oauth-qr.js): open a modal, ask the
 * server to start a passport QR session, render the returned image, then poll
 * until the user confirms on the Doubao app. The server holds the cookie jar
 * and does the identity resolution; the UI only ever sees status + the image.
 */

import { $, html } from '../../../core/dom.js';
import { invoke } from '../../../core/ipc.js';
import { openModal, closeModal } from '../../../components/modal.js';
import { toast } from '../../../components/toast.js';
import { refreshAccounts } from './index.js';

let pollTimer = null;

function clearPolling() {
  if (pollTimer) {
    clearTimeout(pollTimer);
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

/** Start the Doubao QR login flow. */
export async function startDoubaoQrLogin() {
  clearPolling();
  openModal(
    '📱 扫码添加豆包工作账号',
    html`
      <div class="wb-qr-modal">
        <p class="wb-qr-tip">请使用「豆包」App 扫描下方二维码并确认登录：</p>
        <div id="db-qr-target" class="wb-qr-box">
          <div class="wb-qr-loading">正在请求登录二维码...</div>
        </div>
        <div class="wb-qr-poll-status" id="db-qr-poll-status">
          <span class="wb-pulse-dot"></span> 等待扫码...
        </div>
      </div>
    `,
  );

  let sessionId = '';
  try {
    const res = await invoke('channels_qr_start');
    sessionId = res.id;
    const target = $('#db-qr-target');
    if (target && res.image) {
      // `image` is a data URI (PNG or SVG); render as an <img>.
      target.innerHTML = html`<img class="wb-qr-img" alt="登录二维码" src="${res.image}">`;
    }

    // Poll with a variable delay: 2.4s normally, backing off to 6s while the
    // passport reports "busy" (2156) so repeated polls don't keep the account
    // rate-limited. Implemented with setTimeout chain rather than setInterval.
    let delay = 2400;
    const tick = async () => {
      if (!pollTimer) return;
      const overlay = $('#request-modal-overlay');
      if (!overlay || !overlay.classList.contains('active')) {
        clearPolling();
        return;
      }
      delay = 2400;
      try {
        const poll = await invoke('channels_qr_poll', { id: sessionId });
        const statusEl = $('#db-qr-poll-status');
        if (poll.status === 'confirmed') {
          clearPolling();
          if (statusEl) {
            statusEl.innerHTML = html`<span class="wb-qr-status-ok">✅ 登录成功，账号已加入</span>`;
          }
          toast('豆包工作账号已加入', 'ok');
          await refreshAccounts();
          setTimeout(() => closeModal(), 1400);
          return;
        } else if (poll.status === 'scanned') {
          if (statusEl) statusEl.innerHTML = html`<span class="wb-pulse-dot"></span> 已扫码，请在手机上确认...`;
        } else if (poll.status === 'busy') {
          // Transient passport rate-limit (2156). Keep polling, but slower —
          // tearing the session down and re-scanning only adds more load.
          delay = 6000;
          if (statusEl) statusEl.innerHTML = html`<span class="wb-pulse-dot"></span> 服务繁忙，正在自动重试…`;
        } else if (poll.status === 'expired' || poll.status === 'canceled') {
          clearPolling();
          if (statusEl) statusEl.innerHTML = html`<span class="wb-qr-status-err">二维码已失效，请重新扫码</span>`;
          return;
        }
      } catch (err) {
        clearPolling();
        const statusEl = $('#db-qr-poll-status');
        if (statusEl) statusEl.innerHTML = html`<span class="wb-qr-status-err">登录失败: ${err}</span>`;
        return;
      }
      if (pollTimer) pollTimer = setTimeout(tick, delay);
    };
    pollTimer = setTimeout(tick, delay);
  } catch (err) {
    const target = $('#db-qr-target');
    if (target) target.innerHTML = html`<div class="wb-qr-error">生成登录二维码失败: ${err}</div>`;
  }

  // Cancel the server-side session if the dialog closes early.
  const cancelOnClose = setInterval(() => {
    const overlay = $('#request-modal-overlay');
    if (!overlay || !overlay.classList.contains('active')) {
      clearInterval(cancelOnClose);
      clearPolling();
      if (sessionId) invoke('channels_qr_cancel', { id: sessionId }).catch(() => {});
    }
  }, 1000);
}
