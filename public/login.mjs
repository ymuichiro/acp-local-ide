import { openDialog, closeDialog } from './vendor/notelligent-ui/notelligent-ui.mjs';
// Restrict every credential-bearing request to the HTTPS origin of this page.
export function requestApi(path, options = {}, page = location, fetcher = fetch) {
  if (page.protocol !== 'https:' || typeof path !== 'string' || !path.startsWith('/api/'))
    throw new Error('同じHTTPS接続先のAPIを使用してください。');
  const url = new URL(path, page.origin);
  if (url.origin !== page.origin || !url.pathname.startsWith('/api/') || url.hash)
    throw new Error('同じHTTPS接続先のAPIを使用してください。');
  return fetcher(url.href, {
    ...options,
    mode: 'same-origin',
    credentials: 'omit',
    cache: 'no-store',
    redirect: 'error',
    referrerPolicy: 'same-origin'
  });
}

export function mountLogin({ document, onLogin, onLogout, onError }) {
  const dialog = document.getElementById('login-dialog');
  const form = document.getElementById('login-form');
  const id = document.getElementById('login-id');
  const password = document.getElementById('login-password');
  const submit = document.getElementById('login-submit');
  const error = document.getElementById('login-error');
  const logout = document.getElementById('logout');
  function showError(message) {
    error.textContent = message;
    error.hidden = !message;
  }
  function show() {
    showError('');
    password.value = '';
    logout.hidden = true;
    openDialog(dialog, { trigger: null });
  }

  dialog.addEventListener('cancel', (event) => event.preventDefault());
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    if (submit.disabled) return;
    submit.disabled = true;
    showError('');
    let token;
    try {
      const response = await requestApi('/api/auth/login', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'X-Acp-Login': '1' },
        body: JSON.stringify({ id: id.value, password: password.value }),
        signal: AbortSignal.timeout(15000)
      });
      if (!response.ok) {
        const message =
          {
            401: 'IDまたはパスワードが違います。',
            429: 'ログイン試行が多すぎます。少し待ってからお試しください。',
            503: 'ホストの認証設定を確認してください。'
          }[response.status] ?? 'ログインできませんでした。';
        throw new Error(message);
      }
      const result = await response.json();
      if (typeof result.token !== 'string' || !/^[a-f0-9]{64}$/.test(result.token))
        throw new Error('ログイン応答を確認できませんでした。');
      token = result.token;
    } catch (failure) {
      showError(failure.message || 'ログインできませんでした。');
    } finally {
      password.value = '';
      submit.disabled = false;
    }
    if (!token) {
      if (dialog.open && document.activeElement !== id) password.focus({ preventScroll: true });
      return;
    }
    closeDialog(dialog);
    logout.hidden = false;
    try {
      await onLogin(token);
    } catch (failure) {
      onError(failure);
    }
  });
  logout.addEventListener('click', async () => {
    if (logout.disabled) return;
    logout.disabled = true;
    try {
      await onLogout();
    } catch (failure) {
      onError(failure);
    } finally {
      logout.disabled = false;
    }
  });
  return { show };
}
