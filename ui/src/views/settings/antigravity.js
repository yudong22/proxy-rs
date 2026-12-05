/**
 * Antigravity (Google Cloud Code) account management.
 *
 * Paste-token login: the operator supplies a Google OAuth refresh token (or an
 * `auth_code:<code>#verifier:<verifier>` string); the backend exchanges it,
 * discovers the project, and stores the account. The list shows email /
 * project / state and offers toggle / refresh / delete. Commands live in
 * admin_rpc as `ag_*`.
 */

import { $ } from '../../core/dom.js';
import { invoke } from '../../core/ipc.js';
import { toast } from '../../components/toast.js';
import { confirmAction } from '../../components/confirm.js';

function parseInput(text) {
  const t = text.trim();
  if (!t) return null;
  if (t.startsWith('auth_code:')) {
    // auth_code:<code>#verifier:<verifier>[#redirect:<uri>]
    const rest = t.slice('auth_code:'.length);
    const parts = Object.fromEntries(
      rest
        .split('#')
        .map((kv) => {
          const i = kv.indexOf(':');
          return i === -1 ? [kv, ''] : [kv.slice(0, i), kv.slice(i + 1)];
        }),
    );
    return {
      kind: 'auth_code',
      code: parts.code || '',
      verifier: parts.verifier || '',
      redirect_uri: parts.redirect || undefined,
    };
  }
  return { kind: 'refresh_token', refresh_token: t };
}

async function refreshList() {
  const box = $('#antigravity-accounts');
  if (!box) return;
  let data;
  try {
    data = await invoke('ag_accounts_list');
  } catch (e) {
    box.innerHTML = `<p class="hint">读取失败: ${e}</p>`;
    return;
  }
  const rows = data?.accounts || [];
  if (rows.length === 0) {
    box.innerHTML = '<p class="hint">还没有 Antigravity 账号。</p>';
    return;
  }
  box.innerHTML = rows
    .map((a) => {
      const stateLabel = {
        ok: '✅ 可用',
        disabled: '⏸ 已禁用',
        cooldown: '⏳ 冷却中',
        expired: '⏰ 已过期',
        relogin: '⚠️ 需重新登录',
      }[a.state] || a.state;
      const exp = a.expiresAtMs
        ? new Date(a.expiresAtMs).toLocaleString()
        : '未知';
      return `
      <div class="wb-credential-row" data-ag-account="${a.id}">
        <div class="wb-credential-main">
          <div class="wb-credential-label">${a.label || a.id}</div>
          <div class="wb-credential-meta">${a.email || '—'} · 项目 ${a.projectId || '（未发现）'} · ${a.maskedToken}</div>
          <div class="wb-credential-meta">${stateLabel} · 过期 ${exp}${a.lastError ? ' · ' + a.lastError : ''}</div>
        </div>
        <div class="wb-credential-actions">
          <button type="button" class="btn btn-small" data-ag-action="toggle" data-enabled="${a.enabled}">${a.enabled ? '禁用' : '启用'}</button>
          <button type="button" class="btn btn-small" data-ag-action="refresh">刷新</button>
          <button type="button" class="btn btn-small btn-danger" data-ag-action="delete">删除</button>
        </div>
      </div>`;
    })
    .join('');
}

export function initAntigravity() {
  $('#btn-ag-add')?.addEventListener('click', async () => {
    const inputEl = $('#ag-input');
    const labelEl = $('#ag-label');
    const statusEl = $('#ag-status');
    const input = parseInput(inputEl?.value || '');
    if (!input) {
      toast('请先粘贴 refresh_token 或 auth_code', 'error');
      return;
    }
    statusEl.textContent = '正在换取令牌并发现项目…';
    statusEl.className = 'test-result';
    try {
      const out = await invoke('ag_account_add', { input, label: labelEl?.value || '' });
      inputEl.value = '';
      labelEl.value = '';
      if (out?.project_error) {
        statusEl.textContent = `账号已添加，但项目发现失败: ${out.project_error}`;
        statusEl.className = 'test-result error';
      } else {
        statusEl.textContent = `已添加 ${out?.email || out?.id}`;
        statusEl.className = 'test-result ok';
      }
      await refreshList();
    } catch (e) {
      statusEl.textContent = `添加失败: ${e}`;
      statusEl.className = 'test-result error';
    }
  });

  $('#btn-ag-refresh-list')?.addEventListener('click', () => void refreshList());

  $('#antigravity-accounts')?.addEventListener('click', async (e) => {
    const btn = e.target.closest('[data-ag-action]');
    const row = btn?.closest('[data-ag-account]');
    if (!btn || !row) return;
    const id = row.getAttribute('data-ag-account');
    const action = btn.getAttribute('data-ag-action');
    if (action === 'delete') {
      if (!(await confirmAction(`删除 Antigravity 账号 ${id}？`, '删除账号'))) return;
    }
    btn.disabled = true;
    try {
      if (action === 'toggle') {
        const enabled = btn.getAttribute('data-enabled') !== 'true';
        await invoke('ag_account_toggle', { id, enabled });
      } else if (action === 'refresh') {
        await invoke('ag_account_refresh', { id });
        toast('已刷新');
      } else if (action === 'delete') {
        await invoke('ag_account_delete', { id });
        toast('已删除');
      }
      await refreshList();
    } catch (err) {
      toast(`操作失败: ${err}`, 'error');
    } finally {
      btn.disabled = false;
    }
  });

  // Load the list once at boot (empty until accounts exist).
  void refreshList();
}
