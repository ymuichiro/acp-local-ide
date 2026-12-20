// Shared by the isolated browser fixtures for the main UI.
export async function runHistoryCommand(evaluate, waitFor, name) {
  await evaluate("document.querySelector('#palette-toggle').click()");
  const command = `[...document.querySelectorAll('#palette[open] .palette-item')].find(item =>
    item.querySelector('.palette-title')?.textContent === ${JSON.stringify(name)})`;
  await waitFor(`Boolean(${command})`);
  await evaluate(`${command}.click()`);
  await waitFor("!document.querySelector('#palette').open");
}

export async function openHistoryTools(evaluate, waitFor) {
  await runHistoryCommand(evaluate, waitFor, '会話とデータの管理');
  await waitFor("document.querySelector('#history-tools-dialog').open");
}

export async function previewSavedConversation(evaluate, waitFor, { key, title }) {
  await waitFor("!!document.querySelector('#history .session-row')", 20000);
  await evaluate("if (document.querySelector('#sidebar').hidden) document.querySelector('#sidebar-toggle').click()");
  const condition = key
    ? `row.dataset.sessionKey === ${JSON.stringify(key)}`
    : `row.querySelector('.session-name')?.textContent === ${JSON.stringify(title)}`;
  const manage = `[...document.querySelectorAll('#history .session-row')].find(row => ${condition})
    ?.parentElement.querySelector('[data-session-action=manage]')`;
  await waitFor(`(${manage})?.matches(':enabled') && !(${manage}).closest('[hidden], [inert]')`, 20000);
  await evaluate(`(${manage}).click()`);
  const preview = "document.querySelector('#manage-dialog[open] .rust-preview-history:enabled')";
  await waitFor(`Boolean(${preview})`, 20000);
  await evaluate(`${preview}.click()`);
  await waitFor("!document.querySelector('#manage-dialog').open", 20000);
}
