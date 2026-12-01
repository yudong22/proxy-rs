/** Per-row account actions: toggle, test, delete. */

import { $ } from '../../../core/dom.js';
import { invoke } from '../../../core/ipc.js';
import { toast } from '../../../components/toast.js';
import { confirmAction } from '../../../components/confirm.js';
import { refreshAccounts } from './index.js';

export function initAccountActions() {
  $('#channel-accounts')?.addEventListener('click', async (e) => {
    const button = e.target.closest('[data-channel-action]');
    if (!button) return;
    const row = button.closest('[data-channel-account]');
    const id = row?.getAttribute('data-channel-account');
    const channel = $('#channel-select')?.value || 'workbuddy';
    const action = button.getAttribute('data-channel-action');
    if (!id) return;
    if (action === 'delete') {
      if (!await confirmAction(`删除账号 ${id}？`, '删除账号')) return;
    }
    button.disabled = true;
    try {
      if (action === 'toggle') {
        const enabled = button.getAttribute('data-enabled') !== 'true';
        await invoke('channels_account_toggle', { channel, id, enabled });
        toast(enabled ? '已启用' : '已禁用');
      } else if (action === 'test') {
        const out = await invoke('channels_account_test', { channel, id });
        toast(out?.ok ? '测试成功' : `测试失败: ${out?.message || out?.status || ''}`, out?.ok ? 'ok' : 'error');
      } else if (action === 'delete') {
        await invoke('channels_account_delete', { channel, id });
        toast('已删除');
      }
      await refreshAccounts();
    } catch (err) {
      toast('操作失败: ' + err, 'error');
    } finally {
      button.disabled = false;
    }
  });
}
