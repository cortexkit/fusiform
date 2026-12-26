import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { initSync, publish_step } from '../../../dist/publish-wasm/fusiform_publish_wasm.js';

const read = (path) => readFileSync(new URL(path, import.meta.url));
const data = (name) => JSON.parse(read(`../../fusiform-module/data/${name}.json`));
const models = data('models-dev-seed');
const seedMeta = data('models-dev-seed.meta');
const observedAt = BigInt(seedMeta.fetched_at_ms);
const bytes = (value) => Buffer.from(JSON.stringify(value));
const evidence = bytes({
  'input-audio-per-token': data('input-audio-per-token'),
  'output-audio-per-token': data('output-audio-per-token'),
});
const { memory } = initSync({ module: new WebAssembly.Module(read('../../../dist/publish-wasm/fusiform_publish_wasm_bg.wasm')) });

if (process.argv[2] === 'prepare') {
  const empty = Buffer.concat([Buffer.from('CKFI\x01'), createHash('sha256').digest(), Buffer.alloc(8)]);
  const [, index] = publish_step(bytes(models), empty, evidence, observedAt);
  assert.ok(index instanceof Uint8Array);
  process.stdout.write(index);
} else {
  test('a growth poll does not retain a second JSON tree for the diff', (t) => {
    // Prepare in another process: a Wasm instance keeps the pages it allocated
    // on a prior poll, so reusing it would hide this call's memory high-water.
    const prepare = spawnSync(process.execPath, [fileURLToPath(import.meta.url), 'prepare'], {
      maxBuffer: 32 * 1024 * 1024,
    });
    assert.equal(prepare.status, 0, prepare.error?.message ?? prepare.stderr.toString());
    const expectedClones = new Map();
    for (const [provider, { models: rows }] of Object.entries(models)) {
      const clones = new Map();
      expectedClones.set(provider, clones);
      for (const [id, model] of Object.entries(rows)) {
        const clone = `${id}~copy-1`;
        rows[clone] = model;
        clones.set(clone, false);
      }
    }
    const [summary, index] = publish_step(bytes(models), prepare.stdout, evidence, observedAt);
    const decoded = JSON.parse(Buffer.from(summary));
    assert.ok(index instanceof Uint8Array, JSON.stringify(decoded.refusal));
    assert.equal(decoded.model_count, 2 * seedMeta.model_count);
    // The catalog can change between seed refreshes; this poll only adds rows.
    for (const { op, provider, model, fact, value } of decoded.ops) {
      const clones = expectedClones.get(provider);
      assert.equal(op, 'set');
      assert.ok(clones?.has(model), `unexpected change to ${provider}/${model}`);
      if (fact === 'existence') {
        assert.equal(value, 'present');
        clones.set(model, true);
      }
    }
    for (const [provider, clones] of expectedClones) {
      for (const [model, added] of clones) {
        assert.ok(added, `missing existence set for ${provider}/${model}`);
      }
    }
    t.diagnostic(`growth poll: ${memory.buffer.byteLength} bytes (${(memory.buffer.byteLength / 1024 ** 2).toFixed(2)} MiB), ${decoded.ops.length} ops`);
    // This threshold detects a regression toward the full-tree encoder, which used
    // 15,800 bytes per model. It grows with the catalog, and it does not claim the poll
    // fits within a Worker's memory budget.
    assert.ok(memory.buffer.byteLength < 12_600 * decoded.model_count,
      `growth poll used ${memory.buffer.byteLength} bytes of Wasm linear memory`);
  });
}
