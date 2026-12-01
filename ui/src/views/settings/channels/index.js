/**
 * Multi-channel account management wiring.
 * Ported from Buddy2api's generic account page: pick a channel, scan local
 * login files, import selected entries, manage the imported accounts.
 */

import { $ } from '../../../core/dom.js';
import { invoke } from '../../../core/ipc.js';
import { toast } from '../../../components/toast.js';
import { loadChannelPicker, renderDetected, renderAccounts } from './discover.js';
import { initAccountActions } from './accounts.js';
import { startDoubaoQrLogin } from './qr-login.js';

export async function initChannels() {
  initButtons();
  initAccountActions();
  await loadChannelPicker();
}

function initButtons() {
  $('#btn-channel-qr')?.addEventListener('click', () => {
    void startDoubaoQrLogin();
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
  });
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
}
