import assert from 'node:assert/strict';

export async function verifyPromptQueue(evaluate, waitFor) {
  await evaluate(`
    window.promptQueueRequests = [];
    window.fetchBeforePromptQueue = window.fetch;
    window.fetch = function (route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/prompt') window.promptQueueRequests.push(JSON.parse(options.body).text);
      return window.fetchBeforePromptQueue.apply(this, arguments);
    };
    window.submitQueueTestPrompt = (text, shortcut = false) => {
      const field = document.querySelector('#prompt');
      field.value = text;
      field.dispatchEvent(new Event('input', { bubbles: true }));
      const mode = document.querySelector('#send-shortcut').value;
      if (shortcut) field.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', metaKey:mode === "cmd", ctrlKey:mode === "ctrl", bubbles: true, cancelable: true }));
      else document.querySelector('#send').click();
    };
    window.submitQueueTestPrompt('slow queue predecessor');
  `);
  try {
    await waitFor(
      "document.querySelector('#run-status').textContent === '実行中' && !document.querySelector('#send').hidden"
    );
    await evaluate(`
      window.submitQueueTestPrompt('no-permission queue first', true);
      window.submitQueueTestPrompt('no-permission queue remove');
      window.submitQueueTestPrompt('no-permission queue last');
    `);
    const queuedText = "[...document.querySelectorAll('.prompt-queue-text')].map(node => node.textContent)";
    assert.deepEqual(await evaluate(queuedText), [
      'no-permission queue first',
      'no-permission queue remove',
      'no-permission queue last'
    ]);
    assert.equal(
      await evaluate(
        "document.querySelector('#prompt-queue').compareDocumentPosition(document.querySelector('#prompt')) & Node.DOCUMENT_POSITION_FOLLOWING"
      ),
      4
    );
    assert.deepEqual(await evaluate('window.promptQueueRequests'), ['slow queue predecessor']);

    await evaluate(`
      document.querySelector('.prompt-queue-actions button').click();
      const field = document.querySelector('.prompt-queue-edit textarea');
      field.value = 'no-permission queue edited';
      field.form.requestSubmit();
      document.querySelectorAll('.prompt-queue-item')[1].querySelector('.prompt-queue-actions button:last-child').click();
    `);
    assert.deepEqual(await evaluate(queuedText), ['no-permission queue edited', 'no-permission queue last']);
    await waitFor(
      "document.querySelector('#run-status').textContent === '入力待ち' && document.querySelector('#prompt-queue').hidden && window.promptQueueRequests.length === 3 && document.querySelector('#messages').textContent.includes('no-permission queue last')"
    );
    assert.deepEqual(await evaluate('window.promptQueueRequests'), [
      'slow queue predecessor',
      'no-permission queue edited',
      'no-permission queue last'
    ]);
    assert.match(
      await evaluate("document.querySelector('#messages').textContent"),
      /no-permission queue edited[\s\S]*no-permission queue last/
    );

    await evaluate("window.submitQueueTestPrompt('slow queue interrupted')");
    await waitFor("document.querySelector('#run-status').textContent === '実行中'");
    await evaluate(`
      window.submitQueueTestPrompt('no-permission queue manual resume');
      document.querySelector('#stop').click();
    `);
    await waitFor(
      "document.querySelector('#run-status').textContent === '入力待ち' && !document.querySelector('#prompt-queue-resume').disabled"
    );
    assert.deepEqual(await evaluate(queuedText), ['no-permission queue manual resume']);
    assert.equal(await evaluate('window.promptQueueRequests.length'), 4);
    await evaluate("document.querySelector('#prompt-queue-resume').click()");
    await waitFor(
      "document.querySelector('#run-status').textContent === '入力待ち' && document.querySelector('#prompt-queue').hidden && window.promptQueueRequests.length === 5"
    );
    assert.equal(await evaluate('window.promptQueueRequests.at(-1)'), 'no-permission queue manual resume');
  } finally {
    await evaluate(`
      window.fetch = window.fetchBeforePromptQueue;
      delete window.fetchBeforePromptQueue;
      delete window.submitQueueTestPrompt;
      delete window.promptQueueRequests;
    `);
  }
}
