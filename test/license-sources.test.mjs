import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

test('license audit rejects fallback, dirty sources and incomplete coverage before writing', {
  skip: process.platform === 'win32'
}, (t) => {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'acp-license-test-'));
  t.after(() => fs.rmSync(temp, { recursive: true, force: true }));
  const tool = path.join(temp, 'cargo-about');
  const fixture = path.join(temp, 'report.json');
  const output = path.join(temp, 'notice.txt');
  const source = path.join(temp, 'LICENSE');
  const manifest = path.join(temp, 'Cargo.toml');
  fs.writeFileSync(
    tool,
    '#!/usr/bin/env python3\nimport os,sys\nif sys.argv[1:] == ["about", "--version"]: print("cargo-about 0.9.2")\nelse: print(open(os.environ["ACP_TEST_LICENSE_REPORT"], encoding="utf-8").read())\n',
    { mode: 0o700 }
  );
  fs.writeFileSync(source, 'MIT License\nCopyright (c) Example\nPermission granted.\n');
  fs.writeFileSync(manifest, '[package]\nname="fixture"\nversion="1.0.0"\n');
  const pkg = { id: 'fixture-id', name: 'fixture', version: '1.0.0', manifest_path: manifest };
  const report = {
    crates: [{ package: pkg }],
    licenses: [{ id: 'MIT', source_path: source, text: fs.readFileSync(source, 'utf8'), used_by: [{ crate: pkg }] }]
  };
  const run = (value, out = output, option = '--output') => {
    fs.writeFileSync(fixture, JSON.stringify(value));
    return spawnSync('python3', ['scripts/check_license_sources.py', '--cargo-about', tool, option, out], {
      cwd: process.cwd(),
      encoding: 'utf8',
      env: { ...process.env, ACP_TEST_LICENSE_REPORT: fixture }
    });
  };
  const fallback = structuredClone(report);
  fallback.licenses[0].source_path = null;
  fallback.licenses[0].text = 'Copyright (c) <year> <copyright holders>';
  const missing = run(fallback);
  assert.equal(missing.status, 2);
  assert.match(missing.stderr, /fallback text/);
  assert.match(missing.stderr, /placeholder/);
  assert.equal(fs.existsSync(output), false);

  fs.writeFileSync(
    path.join(temp, '.cargo_vcs_info.json'),
    JSON.stringify({ git: { sha1: 'a'.repeat(40), dirty: true } })
  );
  const dirty = structuredClone(report);
  dirty.licenses[0].source_path = 'repo-LICENSE';
  const changed = run(dirty);
  assert.equal(changed.status, 2);
  assert.match(changed.stderr, /marked dirty/);
  assert.equal(fs.existsSync(output), false);

  const local = structuredClone(report);
  local.licenses[0].source_path = 'LICENSE';
  const localOutput = path.join(temp, 'local-notice.txt');
  assert.equal(run(local, localOutput).status, 0);
  assert.match(fs.readFileSync(localOutput, 'utf8'), /Copyright \(c\) Example/);
  local.licenses[0].text = 'different source';
  const mismatch = run(local, path.join(temp, 'mismatch.txt'));
  assert.equal(mismatch.status, 2);
  assert.match(mismatch.stderr, /unavailable or changed/);

  const traversal = structuredClone(report);
  traversal.licenses[0].source_path = '../LICENSE';
  assert.match(run(traversal).stderr, /invalid relative/);

  const link = path.join(temp, 'linked-license');
  fs.symlinkSync(source, link);
  const replaced = structuredClone(report);
  replaced.licenses[0].source_path = link;
  const unsafe = run(replaced);
  assert.equal(unsafe.status, 2);
  assert.match(unsafe.stderr, /unavailable or changed/);
  assert.equal(fs.existsSync(output), false);

  const incomplete = structuredClone(report);
  incomplete.crates.push({ package: { id: 'missing-id' } });
  assert.equal(run(incomplete).status, 1);
  assert.equal(fs.existsSync(output), false);

  const badPackage = { id: 'bad-id', name: 'bad-fixture', version: '2.0.0', manifest_path: manifest };
  const mixed = structuredClone(report);
  mixed.crates.push({ package: badPackage });
  mixed.licenses.push({
    id: 'MIT',
    source_path: null,
    text: 'Copyright (c) <year> <copyright holders> MAGIC_UNTRUSTED',
    used_by: [{ crate: badPackage }]
  });
  const partialOutput = path.join(temp, 'partial.txt');
  const partial = run(mixed, partialOutput, '--partial-output');
  assert.equal(partial.status, 2);
  const partialText = fs.readFileSync(partialOutput, 'utf8');
  assert.match(partialText, /^INCOMPLETE THIRD-PARTY CARGO NOTICES/);
  assert.match(partialText, /Source-checked packages: 1; omitted packages: 1/);
  assert.match(partialText, /bad-fixture 2\.0\.0: no source file/);
  assert.match(partialText, /fixture 1\.0\.0/);
  assert.doesNotMatch(partialText, /MAGIC_UNTRUSTED|<copyright holders>/);
  assert.notEqual(run(mixed, partialOutput, '--partial-output').status, 0);
  assert.equal(fs.readFileSync(partialOutput, 'utf8'), partialText);
  const allVerified = path.join(temp, 'unexpected-partial.txt');
  assert.equal(run(report, allVerified, '--partial-output').status, 1);
  assert.equal(fs.existsSync(allVerified), false);

  assert.equal(run(report).status, 0);
  const notice = fs.readFileSync(output, 'utf8');
  assert.match(notice, /fixture 1\.0\.0/);
  assert.match(notice, /Copyright \(c\) Example/);
  assert.notEqual(run(report).status, 0);
  assert.equal(fs.readFileSync(output, 'utf8'), notice);
});
