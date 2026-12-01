/** Discovery table + channel picker rendering. */

import { $, html, raw } from '../../../core/dom.js';
import { invoke } from '../../../core/ipc.js';

/** Fill the channel <select> from the backend channel list. */
export async function loadChannelPicker() {
  try {
    const res = await invoke('channels_list');
    const select = $('#channel-select');
    if (!select || !res?.channels) return;
    select.innerHTML = res.channels
      .map(c => {
        const n = c.account_count || 0;
        return html`<option value="${c.id}">${c.display_name}${n ? ` · ${n} 个账号` : ' · 无账号'}</option>`;
      })
      .join('');
    const hint = $('#channel-auth-hint');
    if (hint) hint.textContent = res.channels[0]?.auth_hint || '';
    const qrBtn = $('#btn-channel-qr');
    // The QR login only exists for Doubao.
    const syncQrVisibility = () => {
      if (qrBtn) qrBtn.hidden = select.value !== 'doubao';
    };
    syncQrVisibility();
    select.addEventListener('change', () => {
      const current = res.channels.find(c => c.id === select.value);
      if (hint) hint.textContent = current?.auth_hint || '';
      syncQrVisibility();
    });
  } catch (e) {
    console.error('loadChannelPicker:', e);
  }
}

/** Render the discovery result (masked rows only; no secrets in the DOM). */
export function renderDetected(result) {
  const host = $('#channel-detected');
  const tokenInput = $('#channel-preview-token');
  if (!host) return;
  if (tokenInput) tokenInput.value = result?.preview_token || '';
  if (!result || !result.files?.length) {
    host.innerHTML = '<div class="hint">未检测到登录文件。请确认客户端已登录，或填写自定义路径后重新检测。</div>';
    return;
  }
  const rows = result.files.map(f => {
    const state = f.valid ? (f.already_imported ? '已导入' : '可导入') : '无效';
    const cls = !f.valid ? 'bad' : (f.already_imported ? 'warn' : 'ok');
    return html`<tr>
      <td>${f.file_name}<div class="hint mono">${f.path}</div></td>
      <td><span class="badge ${cls}">${state}</span></td>
      <td class="mono">${f.uid_masked || '-'}</td>
      <td>${f.error || f.domain || '-'}</td>
    </tr>`;
  }).join('');
  host.innerHTML = html`<table class="channel-table">
    <thead><tr><th>来源</th><th>状态</th><th>UID</th><th>说明</th></tr></thead>
    <tbody>${raw(rows)}</tbody>
  </table>`;
}

/** Render the masked account table for the active channel. */
export function renderAccounts(accounts) {
  const host = $('#channel-accounts');
  if (!host) return;
  if (!accounts.length) {
    host.innerHTML = '<div class="hint">该渠道还没有导入的账号。</div>';
    return;
  }
  const rows = accounts.map(a => {
    const state = a.enabled ? '启用' : '已禁用';
    return html`<tr data-channel-account="${a.id}">
      <td>${a.nickname || '-'}<div class="hint mono">${a.uid}</div></td>
      <td><span class="badge ${a.enabled ? 'ok' : 'warn'}">${state}</span></td>
      <td class="hint">${a.last_error || ''}</td>
      <td class="channel-actions">
        <button type="button" class="btn btn-small" data-channel-action="toggle" data-enabled="${a.enabled}">${a.enabled ? '禁用' : '启用'}</button>
        <button type="button" class="btn btn-small" data-channel-action="test">测试</button>
        <button type="button" class="btn btn-small btn-danger" data-channel-action="delete">删除</button>
      </td>
    </tr>`;
  }).join('');
  host.innerHTML = html`<table class="channel-table">
    <thead><tr><th>账号</th><th>状态</th><th>说明</th><th>操作</th></tr></thead>
    <tbody>${raw(rows)}</tbody>
  </table>`;
}
