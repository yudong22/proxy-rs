/**
 * Multi-channel account management wiring.
 * Ported from Buddy2api's generic account page: pick a channel, scan local
 * login files, import selected entries, manage the imported accounts.
 */

import { $, html, raw } from '../../../core/dom.js';
import { invoke } from '../../../core/ipc.js';
import { toast } from '../../../components/toast.js';
import { loadChannelPicker, renderDetected, renderAccounts } from './discover.js';
import { initAccountActions } from './accounts.js';
import { startDoubaoQrLogin } from './qr-login.js';
import { renderIdentityPool } from '../credential-pool.js';

export async function initChannels() {
  initButtons();
  initAccountActions();
  await loadChannelPicker();
}

function initButtons() {
  $('#btn-channel-qr')?.addEventListener('click', () => {
    void startDoubaoQrLogin();
  });
  $('#btn-channel-models')?.addEventListener('click', () => {
    void fetchChannelModels();
  });
  $('#btn-channel-test-connection')?.addEventListener('click', () => {
    void testChannelConnection();
  });
  $('#btn-channel-discover')?.addEventListener('click', async () => {
    const channel = $('#channel-select')?.value || 'workbuddy';
    const authDir = $('#channel-auth-dir')?.value.trim() || undefined;
    const btn = $('#btn-channel-discover');
    if (btn) { btn.disabled = true; btn.textContent = '检测中…'; }
    try {
      const result = await invoke('channels_discover', {
        channel,
        ...(authDir ? { auth_dir: authDir } : {}),
      });
      renderDetected(result);
      toast(`检测到 ${result.valid_count || 0} 个有效登录态`);
    } catch (e) {
      toast('检测失败: ' + e, 'error');
      renderDetected(null);
    } finally {
      if (btn) { btn.disabled = false; btn.textContent = '重新检测'; }
    }
  });

  $('#btn-channel-import-all')?.addEventListener('click', async () => {
    const channel = $('#channel-select')?.value || 'workbuddy';
    const token = $('#channel-preview-token')?.value || '';
    if (!token) { toast('请先重新检测', 'error'); return; }
    const btn = $('#btn-channel-import-all');
    if (btn) { btn.disabled = true; btn.textContent = '导入中…'; }
    try {
      const out = await invoke('channels_import', { channel, preview_token: token });
      toast(`导入 ${out.imported || 0} · 更新 ${out.updated || 0}`);
      await refreshAccounts();
      await invoke('channels_discover', { channel });
    } catch (e) {
      toast('导入失败: ' + e, 'error');
    } finally {
      if (btn) { btn.disabled = false; btn.textContent = '一键导入'; }
    }
  });

  $('#channel-select')?.addEventListener('change', () => {
    const input = $('#channel-auth-dir');
    if (input) input.value = '';
    void refreshAccounts();
    // Model list / test result belong to one channel — clear them so the
    // readout never shows a different provider's data.
    const models = $('#channel-models-container');
    if (models) models.innerHTML = '';
    const result = $('#channel-test-result');
    if (result) { result.textContent = ''; result.className = 'test-result'; }
  });
}

/** Fetch the model list for the channel currently selected in the picker. */
async function fetchChannelModels() {
  const channel = $('#channel-select')?.value || 'workbuddy';
  const container = $('#channel-models-container');
  if (!container) return;
  container.innerHTML = '<span class="hint">正在拉取模型列表中...</span>';
  const btn = $('#btn-channel-models');
  if (btn) btn.disabled = true;
  try {
    const res = await invoke('channels_fetch_models', { channel });
    const models = res?.models || [];
    if (!models.length) {
      container.innerHTML = '<span class="hint">未找到可用模型或当前渠道不支持模型列表查询</span>';
    } else {
      const chips = models.map(m => {
        const ratio = m.points_ratio == null ? '' : ` <small class="ratio">×${Number(m.points_ratio).toFixed(2)}</small>`;
        const badge = m.free_badge ? ` <small class="badge">${m.free_badge}</small>` : '';
        const name = m.name && m.name !== m.id ? ` <small>(${m.name})</small>` : '';
        return html`<span class="model-chip" role="button" tabindex="0" title="点击复制模型名" data-model="${m.id}">${raw(`${m.id}${name}${ratio}${badge}`)}</span>`;
      }).join('');
      // Build one HTML fragment and assign once. Concatenating a `raw()`
      // (Raw object) with a string stringifies it to "[object Object]".
      const noteHtml = res?.source === 'builtin'
        ? '<div class="hint">当前无可用账号，显示内置模型清单（倍率可能不是最新）。</div>'
        : '';
      container.innerHTML = html`${raw(noteHtml + chips)}`;
      // Chips are copyable: the id (e.g. `doubao/seed-lite-7b`) is exactly what
      // the client / DSH / Codex config expects, so one click puts it on the
      // clipboard.
      container.querySelectorAll('.model-chip[data-model]').forEach(chip => {
        chip.addEventListener('click', () => copyModelId(chip.dataset.model));
      });
    }
  } catch (e) {
    container.innerHTML = html`<span class="hint err">拉取失败: ${e}</span>`;
  } finally {
    if (btn) btn.disabled = false;
  }
}

/** Copy a model id to the clipboard, reporting via toast. */
async function copyModelId(id) {
  if (!id) return;
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(id);
    } else {
      const ta = document.createElement('textarea');
      ta.value = id;
      document.body.appendChild(ta);
      ta.select();
      document.execCommand('copy');
      ta.remove();
    }
    toast(`已复制: ${id}`, 'ok');
  } catch (e) {
    toast('复制失败: ' + e, 'error');
  }
}

/** Probe the current channel's upstream connectivity. */
async function testChannelConnection() {
  const channel = $('#channel-select')?.value || 'workbuddy';
  const result = $('#channel-test-result');
  if (!result) return;
  result.className = 'test-result';
  result.textContent = '正在测试上游连接...';
  const btn = $('#btn-channel-test-connection');
  if (btn) btn.disabled = true;
  try {
    const res = await invoke('channels_test_connection', { channel });
    const detail =
      typeof res?.detail === 'string' && res.detail.trim()
        ? res.detail
        : typeof res?.status === 'number'
          ? `HTTP ${res.status}`
          : '上游未返回诊断信息';
    if (res?.ok) {
      result.className = 'test-result ok';
      result.textContent = `✓ 连通性测试通过 (${detail})`;
    } else {
      result.className = 'test-result err';
      result.textContent = `✗ 测试异常: ${detail}`;
    }
  } catch (e) {
    result.className = 'test-result err';
    result.textContent = `✗ 连接失败: ${e}`;
  } finally {
    if (btn) btn.disabled = false;
  }
}

/** Refresh the account table for the currently selected channel. */
export async function refreshAccounts() {
  const channel = $('#channel-select')?.value || 'workbuddy';
  try {
    const res = await invoke('channels_accounts_list', { channel });
    renderAccounts(res?.accounts || []);
  } catch (e) {
    renderAccounts([]);
    toast('账号列表加载失败: ' + e, 'error');
  }
  // Imported accounts now live in the merged 身份池; repaint it so a fresh
  // Doubao import (or scan) shows up there immediately.
  void renderIdentityPool();
}
