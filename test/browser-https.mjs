// Helpers for isolated browser fixtures with temporary application identities.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { X509Certificate, createHash } from 'node:crypto';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { promisify } from 'node:util';

const run = promisify(execFile);

export function fixtureTrust(ca) {
  const key = new X509Certificate(Buffer.from(ca, 'base64')).publicKey.export({ type: 'spki', format: 'der' });
  return `--ignore-certificate-errors-spki-list=${createHash('sha256').update(key).digest('base64')}`;
}

export async function createFixtureTrust(root, directory) {
  const { stdout } = await run(
    'cargo',
    ['run', '--quiet', '--locked', '--bin', 'acp-local-ide', '--', 'tls', 'export-ca', '--data-dir', directory],
    { cwd: root, timeout: 120_000 }
  );
  return {
    flag: fixtureTrust(new X509Certificate(stdout).raw.toString('base64')),
    file: path.join(directory, 'https-identity-v1.json')
  };
}

// Capture the browser's session only inside its isolated DevTools fixture.
// The application itself keeps this value in module memory.
const observeFixtureSession = `
  {
    const original = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      const response = await original.apply(this, arguments);
      if (url.origin === location.origin && ['/api/auth/login', '/api/auth/renew'].includes(url.pathname) &&
          response.ok) {
        const value = await response.clone().json();
        if (/^[a-f0-9]{64}$/.test(value.token)) window.fixtureToken = value.token;
      }
      return response;
    };
  }
`;

export async function submitFixtureLogin(evaluate, setup) {
  const origin = new URL(setup.url).origin;
  assert.match(origin, /^https:\/\/127\.0\.0\.1:\d+$/);
  assert.equal(new URL(setup.url).pathname, '/');
  assert.equal(typeof setup.id, 'string');
  assert.equal(typeof setup.password, 'string');
  for (let attempt = 0; attempt < 300; attempt++) {
    let ready;
    try {
      ready = await evaluate(
        `location.origin === ${JSON.stringify(origin)} && document.getElementById('login-dialog')?.open === true`
      );
    } catch {
      // Navigation can replace the execution context.
    }
    if (ready) {
      await evaluate(`(() => {
        if (location.origin !== ${JSON.stringify(origin)} || !document.getElementById('login-dialog')?.open)
          return;
        ${observeFixtureSession}
        document.getElementById('login-id').value = ${JSON.stringify(setup.id)};
        document.getElementById('login-password').value = ${JSON.stringify(setup.password)};
        document.getElementById('login-form').requestSubmit();
      })()`);
      return;
    }
    await sleep(50);
  }
  throw new Error('HTTPS fixture login screen was not available');
}

export async function openFixture(command, evaluate, setup, pathname = '/') {
  const url = new URL(pathname, setup.url);
  assert.equal(url.origin, new URL(setup.url).origin);
  const navigation = await command('Page.navigate', { url: url.href });
  assert.ok(!navigation.errorText, 'HTTPS fixture navigation failed');
  await submitFixtureLogin(evaluate, setup);
  return navigation;
}
