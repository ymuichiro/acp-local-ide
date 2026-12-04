import test from 'node:test';
import assert from 'node:assert/strict';
import { compareReplayText, replayComparisonMessage } from '../public/replay-comparison.mjs';

test('text comparison messages retain the limited scope and uncertainty', () => {
  const toolCalls = {
    status: 'matches',
    localCalls: 1,
    agentCalls: 1,
    sameCallOrder: true,
    differentFields: [],
    missingFields: [],
    otherFieldsUncompared: false
  };
  const relativeOrder = { status: 'matches', localItems: 3, agentItems: 3, otherContentUncompared: false };
  const imageBlocks = { status: 'matches', localBlocks: 1, agentBlocks: 1 };
  const contentOrder = { status: 'partial', localItems: 3, agentItems: 3, otherContentUncompared: true };
  const resourceLinks = { status: 'none', localLinks: 0, agentLinks: 0 };
  const resourceOrder = { status: 'none', localItems: 3, agentItems: 3, otherContentUncompared: true };
  const report = {
    status: 'matches',
    localSegments: 2,
    agentSegments: 2,
    otherContentUncompared: true,
    toolCalls,
    relativeOrder,
    imageBlocks,
    contentOrder,
    resourceLinks,
    resourceOrder
  };
  assert.match(replayComparisonMessage(report), /役割順に連結した比較で一致/);
  assert.match(replayComparisonMessage(report), /比較対象の最終値は一致しました/);
  assert.match(replayComparisonMessage(report), /比較対象の相対順序は一致/);
  assert.match(replayComparisonMessage(report), /画像 ID と再生データのハッシュは一致/);
  assert.match(replayComparisonMessage(report), /本文と画像 ID の比較対象の相対位置・内容は一致/);
  assert.match(replayComparisonMessage(report), /ツール・参照や対応外の通知は含みません/);
  assert.match(replayComparisonMessage(report), /画像の実ファイル.*照合していません/);
  assert.match(replayComparisonMessage(report), /次の要求に画像が含まれるかは確認できません/);
  assert.match(replayComparisonMessage(report), /参照先が読まれたかは確認できず/);
  assert.match(replayComparisonMessage(report), /参照リンクはありません/);
  assert.match(
    replayComparisonMessage({ ...report, resourceLinks: { status: 'matches', localLinks: 1, agentLinks: 1 } }),
    /URI と名前のハッシュおよび役割順は一致/
  );
  assert.match(
    replayComparisonMessage({ ...report, resourceLinks: { status: 'different', localLinks: 1, agentLinks: 0 } }),
    /テキスト等へ変換された場合もあります/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      resourceLinks: { status: 'unavailable', localLinks: 0, agentLinks: 0 },
      resourceOrder: { ...resourceOrder, status: 'unavailable' }
    }),
    /参照リンクは旧形式.*比較できません/
  );
  const matchingLinks = { status: 'matches', localLinks: 1, agentLinks: 1 };
  assert.match(
    replayComparisonMessage({
      ...report,
      resourceLinks: matchingLinks,
      resourceOrder: { ...resourceOrder, status: 'matches', otherContentUncompared: false }
    }),
    /参照リンクと本文・画像の比較対象の相対位置・内容は一致/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      status: 'unavailable',
      localSegments: 0,
      agentSegments: 0,
      contentOrder: { ...contentOrder, status: 'none' },
      resourceLinks: matchingLinks,
      resourceOrder: { status: 'matches', localItems: 2, agentItems: 2, otherContentUncompared: false }
    }),
    /参照リンクと本文・画像の比較対象の相対位置・内容は一致/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      resourceLinks: matchingLinks,
      resourceOrder: { ...resourceOrder, status: 'partial' }
    }),
    /ツールや対応外の通知は含みません/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      resourceLinks: matchingLinks,
      resourceOrder: { ...resourceOrder, status: 'different' }
    }),
    /参照リンクと本文・画像の相対位置、内容または役割に差/
  );
  assert.match(replayComparisonMessage(report), /参照リンクと本文または画像の両方が比較対象にならない/);
  assert.match(
    replayComparisonMessage({
      ...report,
      imageBlocks: { status: 'different', localBlocks: 1, agentBlocks: 0 },
      contentOrder: { ...contentOrder, status: 'different' }
    }),
    /画像 ID と再生データのハッシュに差/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      imageBlocks: { status: 'none', localBlocks: 0, agentBlocks: 0 },
      contentOrder: { ...contentOrder, status: 'none' }
    }),
    /最上位の画像ブロックはありません/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      imageBlocks: { status: 'unavailable', localBlocks: 1, agentBlocks: 0 },
      contentOrder: { ...contentOrder, status: 'unavailable' },
      resourceOrder: { ...resourceOrder, status: 'unavailable' }
    }),
    /画像は形式または上限のため比較できません/
  );
  assert.match(
    replayComparisonMessage({ ...report, contentOrder: { ...contentOrder, status: 'different' } }),
    /相対位置・内容または役割に差/
  );
  assert.match(
    replayComparisonMessage({ ...report, contentOrder: { ...contentOrder, status: 'none' } }),
    /相対位置は比較していません/
  );
  assert.match(
    replayComparisonMessage({ ...report, contentOrder: { ...contentOrder, status: 'unavailable' } }),
    /相対位置は形式または上限のため比較できません/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      toolCalls: { ...toolCalls, status: 'different', differentFields: ['rawOutput'] }
    }),
    /異なる項目: 出力/
  );
  assert.match(
    replayComparisonMessage({ ...report, toolCalls: { ...toolCalls, status: 'partial', missingFields: ['rawInput'] } }),
    /片方にない情報を含む項目: 入力/
  );
  assert.match(
    replayComparisonMessage({ ...report, toolCalls: { ...toolCalls, status: 'different', sameCallOrder: false } }),
    /識別子または順序が異なります/
  );
  assert.match(
    replayComparisonMessage({ ...report, toolCalls: { ...toolCalls, otherFieldsUncompared: true } }),
    /拡張項目などは比較していません/
  );
  assert.match(
    replayComparisonMessage({ ...report, status: 'different', contentOrder: { ...contentOrder, status: 'different' } }),
    /再生が一部である場合/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      status: 'unavailable',
      contentOrder: { ...contentOrder, status: 'unavailable' }
    }),
    /比較できません/
  );
  assert.match(
    replayComparisonMessage({ ...report, relativeOrder: { ...relativeOrder, status: 'different' } }),
    /相対順序に差/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      relativeOrder: { ...relativeOrder, status: 'partial', otherContentUncompared: true }
    }),
    /対応外の通知は順序比較に含みません/
  );
  assert.match(
    replayComparisonMessage({
      ...report,
      toolCalls: { ...toolCalls, status: 'none', localCalls: 0, agentCalls: 0 },
      relativeOrder: { ...relativeOrder, status: 'none' }
    }),
    /相対順序の比較はありません/
  );
  assert.match(
    replayComparisonMessage({ ...report, relativeOrder: { ...relativeOrder, status: 'unavailable' } }),
    /相対順序は比較できません/
  );
  assert.throws(() => replayComparisonMessage({ ...report, status: 'matches', agentSegments: 0 }));
  assert.throws(() => replayComparisonMessage({ ...report, status: '__proto__' }));
  assert.throws(() => replayComparisonMessage({ ...report, localSegments: 8193 }));
  assert.throws(() =>
    replayComparisonMessage({ ...report, toolCalls: { ...toolCalls, differentFields: ['__proto__'] } })
  );
  assert.throws(() =>
    replayComparisonMessage({ ...report, toolCalls: { ...toolCalls, status: 'matches', missingFields: ['rawInput'] } })
  );
  assert.throws(() => replayComparisonMessage({ ...report, toolCalls: { ...toolCalls, localCalls: 513 } }));
  assert.throws(() => replayComparisonMessage({ ...report, relativeOrder: { ...relativeOrder, localItems: 8705 } }));
  assert.throws(() =>
    replayComparisonMessage({
      ...report,
      relativeOrder: { ...relativeOrder, status: 'matches', otherContentUncompared: true }
    })
  );
  assert.throws(() => replayComparisonMessage({ ...report, relativeOrder: { ...relativeOrder, status: 'none' } }));
  assert.throws(() => replayComparisonMessage({ ...report, imageBlocks: { ...imageBlocks, localBlocks: 129 } }));
  assert.throws(() => replayComparisonMessage({ ...report, imageBlocks: { ...imageBlocks, agentBlocks: 0 } }));
  assert.throws(() =>
    replayComparisonMessage({ ...report, imageBlocks: { status: 'none', localBlocks: 1, agentBlocks: 0 } })
  );
  assert.throws(() => replayComparisonMessage({ ...report, imageBlocks: undefined }));
  assert.throws(() => replayComparisonMessage({ ...report, contentOrder: undefined }));
  assert.throws(() => replayComparisonMessage({ ...report, contentOrder: { ...contentOrder, localItems: 8321 } }));
  assert.throws(() => replayComparisonMessage({ ...report, contentOrder: { ...contentOrder, status: 'matches' } }));
  assert.throws(() =>
    replayComparisonMessage({ ...report, contentOrder: { ...contentOrder, status: 'partial', agentItems: 1 } })
  );
  assert.throws(() =>
    replayComparisonMessage({ ...report, imageBlocks: { status: 'none', localBlocks: 0, agentBlocks: 0 } })
  );
  assert.throws(() => replayComparisonMessage({ ...report, resourceLinks: undefined }));
  assert.throws(() =>
    replayComparisonMessage({ ...report, resourceLinks: { status: 'matches', localLinks: 1, agentLinks: 0 } })
  );
  assert.throws(() =>
    replayComparisonMessage({ ...report, resourceLinks: { status: 'different', localLinks: 0, agentLinks: 0 } })
  );
  assert.throws(() =>
    replayComparisonMessage({ ...report, resourceLinks: { status: 'none', localLinks: 129, agentLinks: 0 } })
  );
  assert.throws(() => replayComparisonMessage({ ...report, resourceOrder: undefined }));
  assert.throws(() => replayComparisonMessage({ ...report, resourceOrder: { ...resourceOrder, localItems: 8449 } }));
  assert.throws(() => replayComparisonMessage({ ...report, resourceOrder: { ...resourceOrder, status: 'matches' } }));
  assert.throws(() =>
    replayComparisonMessage({
      ...report,
      resourceLinks: matchingLinks,
      resourceOrder: { ...resourceOrder, status: 'partial', agentItems: 1 }
    })
  );
  assert.throws(() =>
    replayComparisonMessage({ ...report, resourceLinks: { status: 'unavailable', localLinks: 0, agentLinks: 0 } })
  );
});

test('a result for a replaced session is not shown', async () => {
  let current = true,
    resolve;
  const pending = new Promise((done) => {
    resolve = done;
  });
  const run = compareReplayText({
    request: () => pending,
    target: { sessionId: 's', epoch: 'e' },
    current: () => current
  });
  current = false;
  resolve({
    status: 'matches',
    localSegments: 1,
    agentSegments: 1,
    otherContentUncompared: false,
    toolCalls: {
      status: 'none',
      localCalls: 0,
      agentCalls: 0,
      sameCallOrder: true,
      differentFields: [],
      missingFields: [],
      otherFieldsUncompared: false
    }
  });
  await assert.rejects(run, /会話が変わった/);
  await assert.rejects(
    compareReplayText({
      request: () => {
        throw new Error('must not run');
      },
      target: {},
      current: () => false
    }),
    /会話が変わった/
  );
});
