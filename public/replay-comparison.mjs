/** Limited projections are not a reconciliation of whole histories. */
const toolFieldNames = Object.freeze({
  title: '表示名',
  name: 'ツール名',
  kind: '種類',
  status: '状態',
  locations: '対象',
  content: '表示内容',
  rawInput: '入力',
  rawOutput: '出力'
});

function toolComparisonMessage(tool) {
  const listValid = (list) =>
    Array.isArray(list) &&
    list.length <= 8 &&
    list.every((field) => typeof field === 'string' && Object.hasOwn(toolFieldNames, field)) &&
    new Set(list).size === list.length;
  if (
    !tool ||
    typeof tool !== 'object' ||
    Array.isArray(tool) ||
    !['matches', 'different', 'partial', 'unavailable', 'none'].includes(tool.status) ||
    !Number.isSafeInteger(tool.localCalls) ||
    tool.localCalls < 0 ||
    tool.localCalls > 512 ||
    !Number.isSafeInteger(tool.agentCalls) ||
    tool.agentCalls < 0 ||
    tool.agentCalls > 512 ||
    typeof tool.sameCallOrder !== 'boolean' ||
    typeof tool.otherFieldsUncompared !== 'boolean' ||
    !listValid(tool.differentFields) ||
    !listValid(tool.missingFields) ||
    (tool.status === 'none' && (tool.localCalls !== 0 || tool.agentCalls !== 0 || !tool.sameCallOrder)) ||
    (['matches', 'partial'].includes(tool.status) &&
      (!tool.localCalls ||
        tool.localCalls !== tool.agentCalls ||
        !tool.sameCallOrder ||
        tool.differentFields.length)) ||
    (tool.status === 'matches' && tool.missingFields.length) ||
    (tool.status === 'partial' && !tool.missingFields.length) ||
    (tool.status === 'different' && tool.sameCallOrder && !tool.differentFields.length)
  ) {
    throw new Error('ツール通知の比較結果を確認できません。');
  }
  if (tool.status === 'unavailable') return 'ツール通知は形式または上限のため比較できませんでした。';
  if (tool.status === 'none') return '保存・再生された範囲にツール通知はありませんでした。';
  const counts = `ツール通知の対象はローカル ${tool.localCalls} 件、再生 ${tool.agentCalls} 件です。`;
  const order = tool.sameCallOrder ? '' : 'ツールの初回通知の識別子または順序が異なります。';
  const different = tool.differentFields.length
    ? `異なる項目: ${tool.differentFields.map((name) => toolFieldNames[name]).join('・')}。`
    : '';
  const missing = tool.missingFields.length
    ? `片方にない情報を含む項目: ${tool.missingFields.map((name) => toolFieldNames[name]).join('・')}。`
    : '';
  const result =
    tool.status === 'matches'
      ? '比較対象の最終値は一致しました（省略時の既定値を含みます）。'
      : tool.status === 'partial'
        ? '両方にある比較対象の最終値は一致しました（省略時の既定値を含みます）。'
        : '比較対象に差があります。';
  const other = tool.otherFieldsUncompared ? '拡張項目などは比較していません。' : '';
  return `${counts}${result}${order}${different}${missing}${other}`;
}

function relativeOrderMessage(order, tool) {
  if (
    !order ||
    typeof order !== 'object' ||
    Array.isArray(order) ||
    !['matches', 'different', 'partial', 'unavailable', 'none'].includes(order.status) ||
    !Number.isSafeInteger(order.localItems) ||
    order.localItems < 0 ||
    order.localItems > 8704 ||
    !Number.isSafeInteger(order.agentItems) ||
    order.agentItems < 0 ||
    order.agentItems > 8704 ||
    typeof order.otherContentUncompared !== 'boolean' ||
    (order.status !== 'unavailable' && (!order.localItems || !order.agentItems || tool.status === 'unavailable')) ||
    (order.status === 'none' && tool.status !== 'none') ||
    (order.status !== 'none' && order.status !== 'unavailable' && tool.status === 'none') ||
    (['matches', 'partial'].includes(order.status) && (!order.localItems || order.localItems !== order.agentItems)) ||
    (order.status === 'matches' && order.otherContentUncompared) ||
    (order.status === 'partial' && !order.otherContentUncompared)
  ) {
    throw new Error('本文とツール通知の順序を確認できません。');
  }
  if (order.status === 'unavailable') return '本文とツール初回通知の相対順序は比較できませんでした。';
  if (order.status === 'none') return '比較対象にツール初回通知がないため相対順序の比較はありません。';
  const result =
    order.status === 'different'
      ? '本文とツール初回通知の相対順序に差があります。再生が一部である場合や識別子が異なる場合もあります。'
      : '本文とツール初回通知の比較対象の相対順序は一致しました。';
  const other = order.otherContentUncompared ? '画像・参照や対応外の通知は順序比較に含みません。' : '';
  return `${result}${other}同じ役割の連続する本文は結合しています。`;
}

function imageComparisonMessage(images) {
  if (
    !images ||
    typeof images !== 'object' ||
    Array.isArray(images) ||
    !['matches', 'different', 'none', 'unavailable'].includes(images.status) ||
    !Number.isSafeInteger(images.localBlocks) ||
    images.localBlocks < 0 ||
    images.localBlocks > 128 ||
    !Number.isSafeInteger(images.agentBlocks) ||
    images.agentBlocks < 0 ||
    images.agentBlocks > 128 ||
    (images.status === 'none' && (images.localBlocks !== 0 || images.agentBlocks !== 0)) ||
    (images.status === 'matches' && (!images.localBlocks || images.localBlocks !== images.agentBlocks)) ||
    (images.status === 'different' && !images.localBlocks && !images.agentBlocks)
  ) {
    throw new Error('画像の比較結果を確認できません。');
  }
  if (images.status === 'unavailable') return '会話メッセージの画像は形式または上限のため比較できませんでした。';
  if (images.status === 'none') return '比較対象の会話メッセージに最上位の画像ブロックはありませんでした。';
  const counts = `会話メッセージの最上位の画像はローカル ${images.localBlocks} 件、再生 ${images.agentBlocks} 件です。`;
  return (
    counts +
    (images.status === 'matches'
      ? '役割順の画像 ID と再生データのハッシュは一致しました。'
      : '役割順の画像 ID と再生データのハッシュに差があります。再生が一部の場合もあります。')
  );
}

function contentOrderMessage(order, images, textStatus) {
  if (
    !order ||
    typeof order !== 'object' ||
    Array.isArray(order) ||
    !['matches', 'partial', 'different', 'none', 'unavailable'].includes(order.status) ||
    !Number.isSafeInteger(order.localItems) ||
    order.localItems < 0 ||
    order.localItems > 8320 ||
    !Number.isSafeInteger(order.agentItems) ||
    order.agentItems < 0 ||
    order.agentItems > 8320 ||
    typeof order.otherContentUncompared !== 'boolean' ||
    (images.status === 'unavailable' && order.status !== 'unavailable') ||
    (['matches', 'partial'].includes(order.status) &&
      (order.localItems < 2 ||
        order.localItems !== order.agentItems ||
        images.status !== 'matches' ||
        textStatus !== 'matches')) ||
    (order.status === 'matches' && order.otherContentUncompared) ||
    (order.status === 'partial' && !order.otherContentUncompared) ||
    (order.status === 'different' && !order.localItems && !order.agentItems)
  ) {
    throw new Error('本文と画像の相対位置を確認できません。');
  }
  if (order.status === 'unavailable') return '本文と画像の相対位置は形式または上限のため比較できませんでした。';
  if (order.status === 'none') return '本文と画像の両方が比較対象にならないため、相対位置は比較していません。';
  const result =
    order.status === 'different'
      ? '記録上の本文と画像 ID の相対位置・内容または役割に差があります。再生が一部の場合もあります。'
      : '記録上の本文と画像 ID の比較対象の相対位置・内容は一致しました。';
  const other = order.otherContentUncompared ? 'ツール・参照や対応外の通知は含みません。' : '';
  return `${result}${other}連続する同じ役割の本文は結合しています。`;
}

function resourceLinkMessage(links) {
  if (
    !links ||
    typeof links !== 'object' ||
    Array.isArray(links) ||
    !['matches', 'different', 'none', 'unavailable'].includes(links.status) ||
    !Number.isSafeInteger(links.localLinks) ||
    links.localLinks < 0 ||
    links.localLinks > 128 ||
    !Number.isSafeInteger(links.agentLinks) ||
    links.agentLinks < 0 ||
    links.agentLinks > 128 ||
    (links.status === 'none' && (links.localLinks !== 0 || links.agentLinks !== 0)) ||
    (links.status === 'matches' && (!links.localLinks || links.localLinks !== links.agentLinks)) ||
    (links.status === 'different' && !links.localLinks && !links.agentLinks)
  ) {
    throw new Error('ファイル参照の比較結果を確認できません。');
  }
  if (links.status === 'unavailable') return '参照リンクは旧形式、データの不備または上限のため比較できませんでした。';
  if (links.status === 'none') return '比較対象の会話メッセージに参照リンクはありませんでした。';
  const counts = `会話メッセージの参照リンクはローカル ${links.localLinks} 件、再生 ${links.agentLinks} 件です。`;
  return (
    counts +
    (links.status === 'matches'
      ? '記録された URI と名前のハッシュおよび役割順は一致しました。'
      : '記録された URI と名前のハッシュまたは役割順に差があります。再生時にテキスト等へ変換された場合もあります。')
  );
}

function resourceOrderMessage(order, links, images, textStatus) {
  if (
    !order ||
    typeof order !== 'object' ||
    Array.isArray(order) ||
    !['matches', 'partial', 'different', 'none', 'unavailable'].includes(order.status) ||
    !Number.isSafeInteger(order.localItems) ||
    order.localItems < 0 ||
    order.localItems > 8448 ||
    !Number.isSafeInteger(order.agentItems) ||
    order.agentItems < 0 ||
    order.agentItems > 8448 ||
    typeof order.otherContentUncompared !== 'boolean' ||
    ((links.status === 'unavailable' || images.status === 'unavailable') && order.status !== 'unavailable') ||
    (['matches', 'partial'].includes(order.status) &&
      (order.localItems < 2 ||
        order.localItems !== order.agentItems ||
        links.status !== 'matches' ||
        images.status === 'different' ||
        textStatus === 'different')) ||
    (order.status === 'matches' && order.otherContentUncompared) ||
    (order.status === 'partial' && !order.otherContentUncompared) ||
    (order.status === 'different' && !order.localItems && !order.agentItems)
  ) {
    throw new Error('参照リンクと本文・画像の相対位置を確認できません。');
  }
  if (order.status === 'unavailable')
    return '参照リンクと本文・画像の相対位置は旧形式、データの不備または上限のため比較できませんでした。';
  if (order.status === 'none')
    return '参照リンクと本文または画像の両方が比較対象にならないため、相対位置は比較していません。';
  const result =
    order.status === 'different'
      ? '参照リンクと本文・画像の相対位置、内容または役割に差があります。再生が一部の場合もあります。'
      : '参照リンクと本文・画像の比較対象の相対位置・内容は一致しました。';
  const other = order.otherContentUncompared ? 'ツールや対応外の通知は含みません。' : '';
  return `${result}${other}連続する同じ役割の本文は結合しています。`;
}

export function replayComparisonMessage(report) {
  if (
    !report ||
    typeof report !== 'object' ||
    Array.isArray(report) ||
    !['matches', 'different', 'unavailable'].includes(report.status) ||
    !Number.isSafeInteger(report.localSegments) ||
    report.localSegments < 0 ||
    report.localSegments > 8192 ||
    !Number.isSafeInteger(report.agentSegments) ||
    report.agentSegments < 0 ||
    report.agentSegments > 8192 ||
    (report.status !== 'unavailable' && (!report.localSegments || !report.agentSegments)) ||
    typeof report.otherContentUncompared !== 'boolean'
  ) {
    throw new Error('履歴の比較結果を確認できません。');
  }
  const result =
    report.status === 'unavailable'
      ? '旧形式、データの不備または容量上限などにより、テキストを比較できませんでした。'
      : report.status === 'matches'
        ? '再開直前までのユーザーとエージェントのテキストは、役割順に連結した比較で一致しました。'
        : '再開直前までのユーザーとエージェントのテキストは、役割順に連結した比較で異なります。再生が一部である場合や形式の違いもあります。';
  const tool = toolComparisonMessage(report.toolCalls);
  const order = relativeOrderMessage(report.relativeOrder, report.toolCalls);
  const images = imageComparisonMessage(report.imageBlocks);
  const contentOrder = contentOrderMessage(report.contentOrder, report.imageBlocks, report.status);
  const links = resourceLinkMessage(report.resourceLinks);
  const resourceOrder = resourceOrderMessage(
    report.resourceOrder,
    report.resourceLinks,
    report.imageBlocks,
    report.status
  );
  return `${result} ${tool} ${order} ${images} ${contentOrder} ${links} ${resourceOrder} 画像の実ファイル、画像の付加情報やツール出力内の画像は照合していません。この比較では、エージェントの次の要求に画像が含まれるかは確認できません。参照先が読まれたかは確認できず、参照リンクの付加情報、ツールや対応外の内容との相対位置、送信の成否は比較対象外です。ツールの比較は通知された最終値についてのもので、実際の実行内容を証明しません。メッセージ境界や設定などは照合しておらず、履歴は統合・変更していません。`;
}

export async function compareReplayText({ request, target, current }) {
  if (typeof request !== 'function' || typeof current !== 'function' || !current()) {
    throw new Error('会話が変わったため、履歴の比較を中止しました。');
  }
  const result = await request({ target });
  if (!current()) throw new Error('会話が変わったため、履歴の比較結果を表示しません。');
  return replayComparisonMessage(result);
}
