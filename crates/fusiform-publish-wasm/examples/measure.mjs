// Prepare the inputs with `cargo run --locked -p fusiform-publish --example
// measure_seed -- prepare <work-dir>`. Run each mode in a fresh Node process
// so retained linear-memory pages from recovery cannot affect publish results.
import assert from 'node:assert/strict';
import { createHash, webcrypto } from 'node:crypto';
import { closeSync, openSync, readFileSync, readSync, statSync } from 'node:fs';
import { join } from 'node:path';

import {
  history_attestation_signing_bytes, initSync, index_from_snapshot, publish_begin, publish_step, snapshot_bytes,
} from '../../../dist/publish-wasm/fusiform_publish_wasm.js';

const [workDir, mode] = process.argv.slice(2);
assert.ok(workDir && ['recovery', 'publish', 'publish-chunks', 'snapshot'].includes(mode),
  'expected work-dir and recovery, publish, publish-chunks or snapshot');
const read = (name) => readFileSync(join(workDir, name));
const wasm = readFileSync(new URL('../../../dist/publish-wasm/fusiform_publish_wasm_bg.wasm', import.meta.url));
const { memory } = initSync({ module: new WebAssembly.Module(wasm) });
const envelope = read('snapshot-envelope.json');
const { release, state_hash, upstream_observed_at_ms } = JSON.parse(envelope);
const data = (name) => readFileSync(new URL(`../../fusiform-module/data/${name}.json`, import.meta.url));
const evidence = Buffer.concat([
  Buffer.from('{"input-audio-per-token":'), data('input-audio-per-token'),
  Buffer.from(',"output-audio-per-token":'), data('output-audio-per-token'), Buffer.from('}'),
]);

function measure(label, call) {
  const before = memory.buffer.byteLength;
  const start = performance.now();
  const result = call();
  const wallMs = performance.now() - start;
  console.log(`${label}: wall_ms=${wallMs.toFixed(1)} wasm_before_bytes=${before} wasm_peak_bytes=${memory.buffer.byteLength} node_peak_rss_kib=${process.resourceUsage().maxRSS}`);
  return result;
}

function publishChunks(path, index, at) {
  const upload = publish_begin();
  try {
    const fd = openSync(path, 'r');
    try {
      const buffer = Buffer.alloc(64 * 1024);
      for (let n; (n = readSync(fd, buffer)) !== 0;) upload.push(buffer.subarray(0, n));
    } finally {
      closeSync(fd);
    }
  } catch (error) {
    upload.free();
    throw error;
  }
  console.log(`wasm_after_push_bytes=${memory.buffer.byteLength}`);
  return upload.finish(index, evidence, at);
}

if (mode === 'recovery') {
  const input = read('snapshot.json');
  const recovered = measure('index_from_snapshot', () => index_from_snapshot(input));
  assert.deepEqual(Buffer.from(recovered), read('index'));
} else if (mode === 'publish' || mode === 'publish-chunks') {
  const index = read('index');
  const at = BigInt(upstream_observed_at_ms);
  const path = join(workDir, 'one.json');
  console.log(`publish_input_bytes=${statSync(path).size} index_bytes=${index.length}`);
  const [wire, next] = mode === 'publish'
    ? measure('publish_step', () => publish_step(readFileSync(path), index, evidence, at))
    : measure('publish_chunks', () => publishChunks(path, index, at));
  const summary = JSON.parse(Buffer.from(wire));
  assert.equal(summary.ops.length, 1);
  assert.equal(summary.ops[0].fact, 'model.name');
  assert.ok(next instanceof Uint8Array);
  console.log(`models=${summary.model_count} ops=${summary.ops.length} upstream_hash=${summary.upstream_hash} next_date_boundary_ms=${summary.next_date_boundary_ms}`);
} else {
  const models = data('models-dev-seed');
  const curation = read('snapshot-curation.json');
  const signatures = read('snapshot-signatures.json');
  const { kid } = JSON.parse(signatures);
  const bytes = (value) => Buffer.from(JSON.stringify(value));
  const base = readFileSync(new URL('../../fusiform-release/fixtures/release-format-v1/chain/base.json', import.meta.url));
  const history = [{ file: 'base.json', sha256: createHash('sha256').update(base).digest('hex') }];
  const pkcs8 = Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), Buffer.alloc(32, 42)]);
  const key = await webcrypto.subtle.importKey('pkcs8', pkcs8, 'Ed25519', true, ['sign']);
  const { x: public_key } = await webcrypto.subtle.exportKey('jwk', key);
  const preimage = history_attestation_signing_bytes(bytes({ release, state_hash, history }));
  const sig = Buffer.from(await webcrypto.subtle.sign('Ed25519', key, preimage)).toString('base64url');
  console.log(`snapshot_input_bytes=${models.length} node_before_rss_kib=${process.resourceUsage().maxRSS}`);
  const snapshot = measure('snapshot_bytes', () => snapshot_bytes(models, evidence, envelope, curation,
    signatures, bytes(history), bytes({ kid, sig }), bytes({ kid, public_key })));
  // Compare the recovered snapshot index with the expected index after measuring.
  assert.deepEqual(Buffer.from(index_from_snapshot(snapshot)), read('index'));
  console.log(`snapshot_bytes=${snapshot.length}`);
}
