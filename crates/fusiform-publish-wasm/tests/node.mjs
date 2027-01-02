import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash, webcrypto } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import * as wasm from '../../../dist/publish-wasm/fusiform_publish_wasm.js';

import {
  build_release, canonical_json, envelope_signing_bytes, head_signing_bytes,
  history_attestation_signing_bytes, history_day_bytes, index_apply_change,
  index_from_snapshot, initSync, publish_step, snapshot_bytes, upstream_hash,
} from '../../../dist/publish-wasm/fusiform_publish_wasm.js';

const read = (path) => readFileSync(new URL(path, import.meta.url));
const releaseFixture = (name) => read(`../../fusiform-release/fixtures/release-format-v1/${name}`);
const bytes = (value) => Buffer.from(JSON.stringify(value));
const sha256 = (wire) => createHash('sha256').update(wire).digest('hex');
const start = 1795046400000n;
const day = Buffer.from('2026-11-19');
const curation = read('../fixtures/curation.json');

const module = new WebAssembly.Module(read('../../../dist/publish-wasm/fusiform_publish_wasm_bg.wasm'));
initSync({ module });
const snapshot = releaseFixture('snapshot.json');
const { envelope } = JSON.parse(snapshot);
const observedAt = BigInt(envelope.upstream_observed_at_ms);
const change = JSON.parse(releaseFixture('change.json')).change;
const { head } = JSON.parse(releaseFixture('head.json'));
const evidence = read('../fixtures/evidence.json');
const models = read('../fixtures/models-dev.json');

function publishChunks(body, prior, at = observedAt, inputEvidence = evidence) {
  const upload = wasm.publish_begin();
  upload.push(new Uint8Array());
  // Split inside keys, escapes, numbers and UTF-8 rather than at JSON boundaries.
  for (let offset = 0; offset < body.length; offset++) {
    upload.push(body.subarray(offset, offset + 1));
  }
  return upload.finish(prior, inputEvidence, at);
}

test('recover from the release snapshot, publish and replay the new change', () => {
  const prior = index_from_snapshot(snapshot);
  assert.ok(prior instanceof Uint8Array);
  assert.equal(upstream_hash(prior), envelope.upstream_hash);

  const [wire, next] = publish_step(models, prior, evidence, observedAt);
  assert.deepEqual(publishChunks(models, prior), [wire, next]);
  assert.ok(wire instanceof Uint8Array);
  assert.ok(next instanceof Uint8Array);
  const summary = JSON.parse(Buffer.from(wire));
  assert.deepEqual(Object.keys(summary), ['base_upstream_hash', 'conflicts', 'findings', 'held_fact_count', 'held_facts', 'model_count', 'next_date_boundary_ms', 'ops', 'upstream_hash']);
  assert.equal(summary.base_upstream_hash, envelope.upstream_hash);
  assert.deepEqual(wire, Uint8Array.from(bytes(summary)));
  assert.equal(summary.model_count, 2);
  assert.deepEqual(summary.findings, []);
  assert.equal(summary.held_fact_count, 0);
  assert.deepEqual(summary.held_facts, []);
  assert.equal(summary.next_date_boundary_ms, null);
  assert.ok(summary.ops.some(({ op, fact }) => op === 'set' && fact === 'rate.input'));
  assert.equal(upstream_hash(next), summary.upstream_hash);
  const replayed = index_apply_change(prior, bytes({ upstream: summary.ops, curation_set: null }));
  assert.equal(upstream_hash(replayed), summary.upstream_hash);
  assert.notEqual(summary.upstream_hash, envelope.upstream_hash);
  const [repeat] = publish_step(models, next, evidence, observedAt);
  assert.deepEqual(JSON.parse(Buffer.from(repeat)).ops, []);
});

test('reset initializes a fresh Worker-style instance and keeps publish bytes unchanged', () => {
  const original = initSync({ module });
  const prior = index_from_snapshot(snapshot);
  const expected = publishChunks(models, prior);
  const stale = wasm.publish_begin();
  stale.push(models.subarray(0, 5));
  original.memory.grow(8);
  assert.equal(initSync({ module }), original);

  wasm.__wbg_reset_state();
  const fresh = initSync({ module });
  assert.notEqual(fresh.memory, original.memory);
  assert.ok(fresh.memory.buffer.byteLength < original.memory.buffer.byteLength);
  assert.throws(() => stale.push(models.subarray(5)), /stale object/);
  assert.deepEqual(index_from_snapshot(snapshot), prior);
  assert.deepEqual(publish_step(models, prior, evidence, observedAt), expected);
  assert.deepEqual(publishChunks(models, prior), expected);
});

test('chunked ingest preserves diagnostics and exact bytes across JSON boundaries', () => {
  const prior = index_from_snapshot(snapshot);
  const varied = bytes({ ...JSON.parse(models), 'z/脱': { models: {} },
    'one🙂': { name: 'nested\\"\n', models: { 'abc': { type: 'chat', api: {}, capabilities: {} } } } });
  const model = '{"type":"chat","api":{},"capabilities":{}}';
  const provider = `{"models":{"x":${model}}}`;
  const bodies = [
    varied, Buffer.alloc(0), Buffer.from(' \r\n'), Buffer.from(' [1e500] '), Buffer.from('[1,'),
    Buffer.from('{}'), Buffer.from('{"alpha": []}'),
    Buffer.from(`{"alpha":${provider},"\\u0061lpha":${provider}}`),
    Buffer.from(`{"alpha":{"models":{"x":${model},"x":${model}}}}`),
    Buffer.concat([varied, Buffer.from('\n{}')]),
    Buffer.concat([Buffer.from('{"alpha":{"name":"'), Buffer.of(0xff), Buffer.from('"}}')]),
    ...Array.from({ length: 32 }, (_, i) => varied.subarray(0, Math.floor(varied.length * i / 32))),
  ];
  for (const body of bodies) {
    assert.deepEqual(publishChunks(body, prior), publish_step(body, prior, evidence, observedAt),
      `body ending in ${JSON.stringify(body.subarray(-60).toString())}`);
  }
  const malformed = Buffer.from('{');
  assert.deepEqual(publishChunks(malformed, Buffer.alloc(0)),
    publish_step(malformed, Buffer.alloc(0), evidence, observedAt));
  assertError(() => publishChunks(malformed, malformed), 'invalid_index');
  assertError(() => publishChunks(malformed, prior, observedAt, bytes({})), 'invalid_evidence');
});

function assertRefusal(result, reason) {
  const [wire, index] = result;
  assert.ok(wire instanceof Uint8Array);
  assert.equal(index, null);
  const summary = JSON.parse(Buffer.from(wire));
  assert.deepEqual(summary, {
    conflicts: [], ops: [], refusal: { class: reason, detail: summary.refusal?.detail },
  });
  assert.match(summary.refusal.detail, /\S/);
}

function assertError(action, reason) {
  assert.throws(action, (err) => {
    assert.ok(err instanceof Error);
    const { class: klass, detail, ...extra } = JSON.parse(err.message);
    assert.equal(klass, reason);
    assert.match(detail, /\S/);
    assert.deepEqual(extra, {});
    return true;
  });
}

test('publish domain refusals have no replacement index, hash or model count', () => {
  const prior = index_from_snapshot(snapshot);
  assertRefusal(publish_step(models, new Uint8Array(), evidence, observedAt), 'empty_index');
  assertRefusal(publish_step(Buffer.from('{'), prior, evidence, observedAt), 'parse');
  const hundred = Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`model-${i}`, { type: 'chat', api: {}, capabilities: {} }]));
  const [, largeIndex] = publish_step(bytes({ alpha: { models: hundred } }), prior, evidence, observedAt);
  assert.ok(largeIndex instanceof Uint8Array);
  assertRefusal(publish_step(models, largeIndex, evidence, observedAt), 'implausible');
});

test('the v2 publisher refuses a models.dev v1 document without publishing', () => {
  const v1 = bytes({ alpha: { id: 'alpha', models: { mini: {
    id: 'mini', name: 'Mini', cost: { input: 1 }, modalities: { input: ['text'], output: ['text'] },
  } } } });
  const prior = index_from_snapshot(snapshot);
  const original = prior.slice();
  assertRefusal(publish_step(v1, prior, evidence, observedAt), 'parse');
  assert.deepEqual(prior, original);
});

test('boundary errors throw JSON; a late change refusal leaves the input alone', () => {
  const prior = index_from_snapshot(snapshot);
  const original = prior.slice();
  const invalid = Buffer.from('{');
  assertError(() => publish_step(models, invalid, evidence, observedAt), 'invalid_index');
  assertError(() => publish_step(models, prior, bytes({}), observedAt), 'invalid_evidence');
  const wrongSchema = JSON.parse(evidence);
  wrongSchema['output-audio-per-token'].schema = 'input-audio-per-token/v1';
  assertError(() => publish_step(models, prior, bytes(wrongSchema), observedAt), 'invalid_evidence');
  assertError(() => index_from_snapshot(invalid), 'invalid_snapshot');
  const tampered = JSON.parse(snapshot);
  tampered.state.upstream.zeta.models.mini['limit.context'] += 1;
  assertError(() => index_from_snapshot(bytes(tampered)), 'snapshot_hash_mismatch');
  assertError(() => index_apply_change(prior, invalid), 'invalid_change');
  const wrongPredecessor = structuredClone(change);
  wrongPredecessor.upstream[0].value = 'Must not stick';
  assertError(() => index_apply_change(prior, bytes(wrongPredecessor)), 'absent_fact');
  const op = change.upstream[0];
  assertError(() => index_apply_change(prior, bytes({ ...change, upstream: [op, op] })), 'unsorted_or_duplicate');
  assertError(() => index_apply_change(prior, bytes({ ...change, upstream: [{ ...op, provider: 'absent' }] })), 'unknown_provider');
  const removals = ['existence', 'rate.input'].map((fact) => ({ op: 'remove', provider: 'alpha', model: '-', fact }));
  assertError(() => index_apply_change(prior, bytes({ ...change, upstream: removals })), 'orphan_provider_facts');
  assert.deepEqual(prior, original);
  assert.equal(upstream_hash(prior), envelope.upstream_hash);
  assertError(() => upstream_hash(invalid), 'invalid_index');
  assertError(() => envelope_signing_bytes(invalid), 'invalid_envelope');
  assertError(() => head_signing_bytes(invalid), 'invalid_head');
});

test('native Rust matches WASM hashes and verifies Node WebCrypto signatures', async () => {
  const { sign } = await testKey();
  const envelopeBytes = envelope_signing_bytes(Buffer.from(JSON.stringify(envelope, null, 2)));
  const changed = { ...envelope, published_at_ms: envelope.published_at_ms + 1 };
  const changedBytes = envelope_signing_bytes(bytes(changed));
  assert.equal(changedBytes.length, envelopeBytes.length);
  assert.equal(envelopeBytes.filter((byte, i) => byte !== changedBytes[i]).length, 1);
  const previous = index_from_snapshot(snapshot);
  const [, next] = publish_step(models, previous, evidence, observedAt);
  checkInRust({
    recovered_hash: upstream_hash(previous),
    published_hash: upstream_hash(next),
    envelope_signature: await sign(envelopeBytes),
    changed_envelope: JSON.parse(Buffer.from(changedBytes)),
    head_signature: await sign(head_signing_bytes(bytes(head))),
  });
});

async function testKey(seed = 42, kid = 'release-format-v1-test-key') {
  // RFC 8410 PKCS#8 prefix; the default seed matches the release fixtures.
  const pkcs8 = Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), Buffer.alloc(32, seed)]);
  const key = await webcrypto.subtle.importKey('pkcs8', pkcs8, 'Ed25519', true, ['sign']);
  const { x } = await webcrypto.subtle.exportKey('jwk', key);
  return {
    publicKey: bytes({ kid, public_key: x }),
    sign: async (message) => ({ kid, sig: Buffer.from(await webcrypto.subtle.sign('Ed25519', key, message)).toString('base64url') }),
  };
}

function checkInRust(input, ...args) {
  const result = spawnSync('cargo', ['run', '--quiet', '--locked', '-p', 'fusiform-publish-wasm', '--example', 'check_node', '--', ...args], {
    cwd: new URL('../../../', import.meta.url), input: bytes(input), encoding: 'utf8',
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
}

function emptyIndex() {
  // Use recovery rather than making JavaScript depend on the opaque index format.
  return index_from_snapshot(bytes({
    envelope: { ...envelope, release: 1, parent: null, upstream_hash: sha256(Buffer.alloc(0)) },
    signatures: { kid: '', sig: '' }, state: { curation_set: null, upstream: {} },
  }));
}

async function signedRelease(sign, summary, raw, previous, number, time, observed, keys) {
  const unsigned = Buffer.from(build_release(summary, raw, previous, number, time, observed, keys));
  const body = JSON.parse(unsigned).envelope;
  assert.ok(body, unsigned.toString());
  assert.equal(BigInt(body.upstream_observed_at_ms), observed);
  const env = envelope_signing_bytes(bytes(body));
  const signatures = await sign(env);
  // Do not round-trip the release/change through JS numbers when adding a signature.
  const wire = Buffer.from(canonical_json(Buffer.concat([
    unsigned.subarray(0, -1), Buffer.from(',"signatures":'), bytes(signatures), Buffer.from('}'),
  ])));
  return { wire, body, env, signatures };
}

async function signedHistory(sign, release, base, daily) {
  const history = [
    { file: 'base.json', sha256: sha256(base) },
    { file: 'days/2026-11-19.json', sha256: sha256(daily) },
  ];
  const attestation = { release: release.body.release, state_hash: release.body.state_hash, history };
  const historySignature = await sign(history_attestation_signing_bytes(bytes(attestation)));
  return { history, historySignature };
}

function snapshotState(wire) {
  // Splice the last top-level field without rounding its JSON numbers.
  return wire.subarray(wire.indexOf(Buffer.from(',"state":')) + 9, -1);
}

test('recover the release-1 index from its bare genesis change', () => {
  const exactNumbers = (_key, value, context) =>
    typeof value === 'number' ? JSON.rawJSON(context.source) : value;
  const { envelope, signatures, change } = JSON.parse(releaseFixture('chain/release-1.json'), exactNumbers);
  const { tables: { era } } = JSON.parse(releaseFixture('chain/base.json'));
  // Use the frozen history base, not the change, for the release-1 snapshot's facts.
  const upstream = {};
  for (const { provider_id, model_id, fact_key, value_json } of era) {
    const row = upstream[provider_id] ??= { provider: {}, models: {} };
    const facts = model_id === null ? row.provider : (row.models[model_id] ??= {});
    facts[fact_key] = JSON.parse(value_json, exactNumbers);
  }
  const snapshot = bytes({ envelope, signatures, state: { upstream, curation_set: change.curation_set } });
  const index = wasm.index_from_genesis_change(bytes(change));
  assert.equal(upstream_hash(index), envelope.upstream_hash);
  assert.deepEqual(index, index_from_snapshot(snapshot));

  const [{ value: _, ...first }, ...rest] = change.upstream;
  const recover = (upstream) => wasm.index_from_genesis_change(bytes({ ...change, upstream }));
  assertError(() => recover([{ ...first, op: 'remove' }, ...rest]), 'invalid_genesis_change');
  assertError(() => recover([{ ...first, value: null }, { ...first, value: 'replacement' }, ...rest]),
    'invalid_genesis_change');
});

test('rebuild the frozen release-format chain bytes from historical facts', async () => {
  const { sign, publicKey } = await testKey();
  let prior = emptyIndex();
  let parent = Buffer.alloc(0);
  let release;
  for (const number of [1, 2]) {
    const expected = releaseFixture(`chain/release-${number}.json`);
    const frozen = JSON.parse(expected);
    const next = index_apply_change(prior, bytes({ upstream: frozen.change.upstream, curation_set: null }));
    const summary = bytes({ base_upstream_hash: upstream_hash(prior), ops: frozen.change.upstream,
      upstream_hash: upstream_hash(next) });
    release = await signedRelease(sign, summary, curation, parent, BigInt(number),
      BigInt(frozen.envelope.published_at_ms), BigInt(frozen.envelope.upstream_observed_at_ms));
    assert.deepEqual(release.wire, expected);
    parent = release.env;
    prior = next;
  }
  const dayFile = Buffer.from(history_day_bytes(day, release.wire));
  assert.deepEqual(dayFile, releaseFixture('chain/days/2026-11-19.json'));
  const expected = releaseFixture('chain/snapshot.json');
  const { history, historySignature } = await signedHistory(sign, release, releaseFixture('chain/base.json'), dayFile);
  const actual = wasm.snapshot_bytes_from_state(snapshotState(expected), release.env,
    bytes(release.signatures), bytes(history), bytes(historySignature), publicKey);
  assert.deepEqual(Buffer.from(actual), expected);
});

test('build and sign the live v2 release chain, history and snapshot for the Rust consumer', async () => {
  const { sign, publicKey } = await testKey();
  const renamed = JSON.parse(models);
  renamed.zeta.models.mini.name = 'Mini 2';
  const changedModels = bytes(renamed);
  function comparePaths(body, prior, at) {
    const chunked = publishChunks(body, prior, at);
    assert.deepEqual(chunked, publish_step(body, prior, evidence, at));
    return chunked;
  }
  const [genesis, after1] = comparePaths(models, emptyIndex(), start - 2n);
  const [changed, after2] = comparePaths(changedModels, after1, start - 1n);
  const [unchanged] = comparePaths(changedModels, after2, start + 86399998n);
  const newCuration = Buffer.from(curation.toString().replace('"version":1', '"version":2'));
  const r1 = await signedRelease(sign, genesis, curation, Buffer.alloc(0), 1n, start - 1n, start - 2n);
  const r2 = await signedRelease(sign, changed, curation, r1.env, 2n, start, start - 1n);
  const r3 = await signedRelease(sign, unchanged, newCuration, r2.env, 3n, start + 86399999n, start + 86399998n);
  const genesisOps = JSON.parse(r1.wire).change.upstream;
  const modelTypes = genesisOps.filter(({ fact }) => fact === 'model.type');
  assert.deepEqual(modelTypes, [
    { op: 'set', provider: 'alpha', model: '-', fact: 'model.type', value: 'chat' },
    { op: 'set', provider: 'zeta', model: 'mini', fact: 'model.type', value: 'chat' },
  ]);
  assert.deepEqual(genesisOps.filter(({ fact }) => fact !== 'model.type'),
    JSON.parse(releaseFixture('chain/release-1.json')).change.upstream);
  assert.deepEqual(JSON.parse(r2.wire).change.upstream,
    [{ op: 'set', provider: 'zeta', model: 'mini', fact: 'model.name', value: 'Mini 2' }]);
  assert.deepEqual(JSON.parse(r3.wire).change.upstream, []);
  const dayFile = Buffer.from(history_day_bytes(day, r2.wire));
  const fullDay = Buffer.from(history_day_bytes(day, Buffer.concat([r2.wire, Buffer.from('\n'), r3.wire])));
  assert.deepEqual(JSON.parse(fullDay).releases.map((r) => r.envelope.release), [2, 3]);

  const base = JSON.parse(releaseFixture('chain/base.json'));
  const eraTemplate = base.tables.era[0];
  base.tables.era = genesisOps.map(({ provider, model, fact, value }, i) => ({
    ...eraTemplate, id: i + 1, provider_id: provider, model_id: model, fact_key: fact,
    value_json: JSON.stringify(value), boundary_at_ms: r1.body.upstream_observed_at_ms,
  }));
  const baseFile = Buffer.from(canonical_json(bytes(base)));
  const { history, historySignature } = await signedHistory(sign, r2, baseFile, dayFile);
  const snapshot = Buffer.from(snapshot_bytes(changedModels, evidence, r2.env, curation,
    bytes(r2.signatures), bytes(history), bytes(historySignature), publicKey));
  const r1History = [{ file: 'base.json', sha256: sha256(baseFile) }];
  const r1HistorySignature = await sign(history_attestation_signing_bytes(bytes({
    release: 1, state_hash: r1.body.state_hash, history: r1History,
  })));
  const previous = snapshot_bytes(models, evidence, r1.env, curation, bytes(r1.signatures),
    bytes(r1History), bytes(r1HistorySignature), publicKey);
  assert.deepEqual(Buffer.from(wasm.snapshot_bytes_from_previous(previous, r2.wire,
    bytes(history), bytes(historySignature), publicKey)), snapshot);
  assert.deepEqual(Buffer.from(wasm.snapshot_bytes_from_state(snapshotState(snapshot), r2.env,
    bytes(r2.signatures), bytes(history), bytes(historySignature), publicKey)), snapshot);
  assert.equal(upstream_hash(index_from_snapshot(snapshot)), upstream_hash(after2));
  const refusal = (wire) => JSON.parse(Buffer.from(wire)).refusal.class;
  assert.equal(refusal(build_release(unchanged, curation, r2.env, 3n, start + 86399999n, start + 86399998n)), 'nothing_to_publish');
  assert.equal(refusal(build_release(unchanged, curation, r1.env, 3n, start + 86399999n, start + 86399998n)), 'invalid_parent');
  assert.equal(refusal(history_day_bytes(day, r1.wire)), 'history_import_release');
  assert.equal(refusal(snapshot_bytes(changedModels, evidence, r2.env, curation,
    bytes(r2.signatures), bytes(history.toReversed()), bytes(historySignature), publicKey)), 'invalid_history_signature');

  checkInRust({
    releases: [r1, r2, r3].map((r) => r.wire.toString()),
    snapshot: snapshot.toString(),
    base: baseFile.toString(),
    day: dayFile.toString(),
  }, 'chain');
});

test('snapshot replay keeps held values, applies set and remove ops, and verifies the chain', async () => {
  const { sign, publicKey } = await testKey();
  const first = JSON.parse(models);
  first.zeta.models.mini.limit = { context: 1000, output: 10 };
  first.zeta.models.mini.name = 'Original';
  const raw1 = bytes(first);
  const [genesis, after1] = publish_step(raw1, emptyIndex(), evidence, start - 2n);
  const r1 = await signedRelease(sign, genesis, curation, Buffer.alloc(0), 1n, start - 1n, start - 2n);
  const history = [{ file: 'base.json', sha256: sha256(releaseFixture('chain/base.json')) }];
  const attest = (body) => sign(history_attestation_signing_bytes(bytes({
    release: body.release, state_hash: body.state_hash, history,
  })));
  const previous = snapshot_bytes(raw1, evidence, r1.env, curation, bytes(r1.signatures),
    bytes(history), bytes(await attest(r1.body)), publicKey);
  assert.ok(JSON.parse(Buffer.from(previous)).state, Buffer.from(previous).toString());

  first.zeta.models.mini.limit = { context: 'refused' };
  first.zeta.models.mini.name = 'Renamed';
  delete first.alpha.models['-'].cost;
  const raw2 = bytes(first);
  const [summary, after2] = publish_step(raw2, after1, evidence, start - 1n);
  assert.deepEqual(publishChunks(raw2, after1, start - 1n), [summary, after2]);
  const summaryBody = JSON.parse(Buffer.from(summary));
  assert.equal(summaryBody.held_fact_count, 1);
  assert.deepEqual(summaryBody.held_facts, [{ provider: 'zeta', model: 'mini', fact: 'limit.context' }]);
  assert.deepEqual(summaryBody.ops, [
    { op: 'remove', provider: 'alpha', model: '-', fact: 'rate.input' },
    { op: 'set', provider: 'zeta', model: 'mini', fact: 'limit.output', value: null },
    { op: 'set', provider: 'zeta', model: 'mini', fact: 'model.name', value: 'Renamed' },
  ]);
  delete summaryBody.held_facts;
  assert.deepEqual(
    build_release(summary, curation, r1.env, 2n, start, start - 1n),
    build_release(bytes(summaryBody), curation, r1.env, 2n, start, start - 1n),
  );
  const r2 = await signedRelease(sign, summary, curation, r1.env, 2n, start, start - 1n);
  const nextCuration = Buffer.from(curation.toString().replace('"version":1', '"version":2'));
  const r3Summary = bytes({ base_upstream_hash: r2.body.upstream_hash, upstream_hash: r2.body.upstream_hash, ops: [] });
  const r3 = await signedRelease(sign, r3Summary, nextCuration, r2.env, 3n, start + 86400000n, start - 1n);
  const nextHistorySignature = bytes(await attest(r3.body));
  const build = (base, lines, historySignature = nextHistorySignature) =>
    Buffer.from(wasm.snapshot_bytes_from_previous(base, lines, bytes(history), historySignature, publicKey));
  const lines = Buffer.concat([r2.wire, Buffer.from('\n'), r3.wire, Buffer.from('\n')]);

  // Use the previous state and independently apply the expected changes.
  const state = JSON.parse(snapshotState(Buffer.from(previous)), (_key, value, context) =>
    typeof value === 'number' ? JSON.rawJSON(context.source) : value);
  state.curation_set.version = 2;
  delete state.upstream.alpha.models['-']['rate.input'];
  const mini = state.upstream.zeta.models.mini;
  mini['limit.output'] = null;
  mini['model.name'] = 'Renamed';
  const expected = Buffer.from(wasm.snapshot_bytes_from_state(bytes(state), r3.env,
    bytes(r3.signatures), bytes(history), nextHistorySignature, publicKey));
  assert.ok(JSON.parse(expected).state, expected.toString());
  assert.equal(JSON.parse(expected).state.upstream.zeta.models.mini['limit.context'], 1000);
  assert.deepEqual(build(previous, lines), expected);

  const refusal = (wire) => JSON.parse(Buffer.from(wire)).refusal.class;
  assert.equal(refusal(snapshot_bytes(raw2, evidence, r2.env, curation, bytes(r2.signatures),
    bytes(history), bytes(await attest(r2.body)), publicKey)), 'snapshot_hash_mismatch');
  assert.equal(refusal(build(previous, r3.wire)), 'invalid_parent');
  assert.equal(refusal(build(previous, Buffer.alloc(0))), 'empty_release_range');
  assert.equal(refusal(build(previous, lines, bytes(r3.signatures))), 'invalid_history_signature');
  assert.equal(refusal(build(previous, Buffer.from(lines.toString().replace('Renamed', 'Corrupted')))), 'change_hash_mismatch');
  assert.equal(refusal(build(previous, Buffer.from(lines.toString().replace(r3.signatures.sig, r2.signatures.sig)))), 'invalid_release_signature');
  const tamperedBase = Buffer.from(Buffer.from(previous).toString().replace('"limit.context":1000', '"limit.context":1001'));
  assert.equal(refusal(build(tamperedBase, lines)), 'snapshot_hash_mismatch');
  const mismatching = { ...r2.body, upstream_hash: r1.body.upstream_hash, state_hash: r1.body.state_hash };
  const mismatchingWire = Buffer.from(r2.wire.toString().replace(r2.body.upstream_hash, mismatching.upstream_hash)
    .replace(r2.body.state_hash, mismatching.state_hash)
    .replace(r2.signatures.sig, (await sign(envelope_signing_bytes(bytes(mismatching)))).sig));
  assert.equal(refusal(build(previous, mismatchingWire, bytes(await attest(mismatching)))), 'snapshot_hash_mismatch');
});

test('snapshot from state streams the signed upstream and rejects tampering', async () => {
  const { publicKey, sign } = await testKey();
  const expected = releaseFixture('chain/snapshot.json');
  const { envelope, state, signatures, history_attestation: attestation } = JSON.parse(expected);
  const build = (input, releaseSignatures = signatures, historySignatures = attestation.signatures) =>
    Buffer.from(wasm.snapshot_bytes_from_state(input, bytes(envelope), bytes(releaseSignatures),
      bytes(attestation.body.history), bytes(historySignatures), publicKey));
  const stateWire = snapshotState(expected);
  assert.deepEqual(build(stateWire), expected);

  const refusal = (wire) => JSON.parse(wire).refusal.class;
  const changedUpstream = Buffer.from(stateWire.toString().replace('"existence":"present"', '"existence":"withdrawn"'));
  assert.equal(refusal(build(changedUpstream)), 'snapshot_hash_mismatch');
  assert.equal(refusal(build(bytes({ ...state, curation_set: { ...state.curation_set, version: 99 } }))), 'snapshot_curation_mismatch');
  assert.equal(refusal(build(stateWire, attestation.signatures)), 'invalid_release_signature');
  assert.equal(refusal(build(stateWire, signatures, signatures)), 'invalid_history_signature');

  // The other fixture has provider-level facts. They hash before model facts
  // but serialize after models in a canonical provider object.
  const providerFixture = JSON.parse(releaseFixture('snapshot.json'));
  const body = { release: providerFixture.envelope.release, state_hash: providerFixture.envelope.state_hash,
    history: attestation.body.history };
  const providerHistorySignature = await sign(history_attestation_signing_bytes(bytes(body)));
  const providerSnapshot = wasm.snapshot_bytes_from_state(bytes(providerFixture.state),
    bytes(providerFixture.envelope), bytes(providerFixture.signatures), bytes(body.history),
    bytes(providerHistorySignature), publicKey);
  assert.deepEqual(providerSnapshot, canonical_json(bytes({ ...providerFixture,
    history_attestation: { body, signatures: providerHistorySignature } })));
});

test('release key list replays through a closed key checkpoint', async () => {
  const a = await testKey(43, 'test-a');
  const b = await testKey(44, 'test-b');
  const model = JSON.parse(models);
  const [genesis, after1] = publish_step(models, emptyIndex(), evidence, start - 2n);
  model.zeta.models.mini.name = 'Checkpoint name';
  const raw2 = bytes(model);
  const [second, after2] = publish_step(raw2, after1, evidence, start - 1n);
  model.zeta.models.mini.limit = { context: 2048 };
  const raw3 = bytes(model);
  const [third] = publish_step(raw3, after2, evidence, start);

  const r1 = await signedRelease(a.sign, genesis, curation, Buffer.alloc(0), 1n, start - 1n, start - 2n);
  const r2 = await signedRelease(a.sign, second, curation, r1.env, 2n, start, start - 1n);
  const r3 = await signedRelease(b.sign, third, curation, r2.env, 3n, start + 1n, start);
  const history = [{ file: 'base.json', sha256: sha256(releaseFixture('chain/base.json')) }];
  const attest = async (signer, body) => bytes(await signer.sign(history_attestation_signing_bytes(bytes({
    release: body.release, state_hash: body.state_hash, history,
  }))));
  const history1 = await attest(a, r1.body);
  const history2 = await attest(a, r2.body);
  const history3 = await attest(b, r3.body);
  const build = (raw, release, signature, key) => Buffer.from(snapshot_bytes(raw, evidence,
    release.env, curation, bytes(release.signatures), bytes(history), signature, key));
  const previous = build(models, r1, history1, a.publicKey);
  const checkpoint = build(raw2, r2, history2, a.publicKey);
  const expected = build(raw3, r3, history3, b.publicKey);
  const closed = { ...JSON.parse(a.publicKey), until: { release: 2, state_hash: r2.body.state_hash } };
  const open = JSON.parse(b.publicKey);
  const keys = (first = closed) => bytes({ keys: [first, open] });
  const lines = Buffer.concat([r2.wire, Buffer.from('\n'), r3.wire]);
  const replay = (key = keys(), base = previous, releases = lines, signature = history3) =>
    Buffer.from(wasm.snapshot_bytes_from_previous(base, releases, bytes(history), signature, key));

  const mini = JSON.parse(expected).state.upstream.zeta.models.mini;
  assert.equal(mini['model.name'], 'Checkpoint name');
  assert.equal(mini['limit.context'], 2048);
  const replayed = replay();
  assert.ok(JSON.parse(replayed).state, replayed.toString());
  assert.deepEqual(replayed, expected);
  assert.deepEqual(replay(keys(), checkpoint, r3.wire), expected);
  assert.deepEqual(build(raw3, r3, history3, keys()), expected);
  const fromState = (key, signature = history2) => Buffer.from(wasm.snapshot_bytes_from_state(
    snapshotState(checkpoint), r2.env, bytes(r2.signatures), bytes(history), signature, key));
  assert.deepEqual(fromState(keys()), checkpoint);
  // The unbounded key may attest a release at or before the other key's checkpoint.
  const earlyHistory = await attest(b, r2.body);
  assert.deepEqual(fromState(keys(), earlyHistory), replay(keys(), previous, r2.wire, earlyHistory));
  assert.equal(JSON.parse(fromState(keys(), earlyHistory)).history_attestation.signatures.kid, open.kid);
  const openR1 = await signedRelease(b.sign, genesis, curation, Buffer.alloc(0), 1n, start - 1n, start - 2n);
  const openPrevious = build(models, openR1, await attest(b, openR1.body), b.publicKey);
  assert.deepEqual(replay(keys(), openPrevious), expected);

  const refusal = (wire) => JSON.parse(wire).refusal?.class;
  const wrongHash = keys({ ...closed, until: { ...closed.until, state_hash: '0'.repeat(64) } });
  assert.equal(refusal(replay(wrongHash)), 'checkpoint_mismatch');
  assert.equal(refusal(replay(wrongHash, checkpoint, r3.wire)), 'checkpoint_mismatch');
  assert.equal(refusal(fromState(wrongHash)), 'checkpoint_mismatch');
  // A checkpoint matching the signed hash is not enough if replay produced different facts.
  const signedButWrong = { ...r2.body, upstream_hash: r1.body.upstream_hash, state_hash: r1.body.state_hash };
  const wrongWire = Buffer.from(r2.wire.toString().replace(r2.body.upstream_hash, signedButWrong.upstream_hash)
    .replace(r2.body.state_hash, signedButWrong.state_hash)
    .replace(r2.signatures.sig, (await a.sign(envelope_signing_bytes(bytes(signedButWrong)))).sig));
  assert.equal(refusal(replay(keys({ ...closed, until: { release: 2, state_hash: r1.body.state_hash } }),
    previous, Buffer.concat([wrongWire, Buffer.from('\n'), r3.wire]))), 'checkpoint_mismatch');
  const closedR3 = await signedRelease(a.sign, third, curation, r2.env, 3n, start + 1n, start);
  assert.equal(refusal(replay(keys(), checkpoint, closedR3.wire)), 'signer_closed');
  assert.equal(refusal(build(raw3, closedR3, history3, keys())), 'signer_closed');
  const lateHistory = await attest(a, r3.body);
  assert.equal(refusal(replay(keys(), previous, lines, lateHistory)), 'signer_closed');
  assert.equal(refusal(build(raw3, r3, lateHistory, keys())), 'signer_closed');
  const unknown = await testKey(45, 'test-unknown');
  const unknownR3 = await signedRelease(unknown.sign, third, curation, r2.env, 3n, start + 1n, start);
  assert.equal(refusal(replay(keys(), checkpoint, unknownR3.wire)), 'invalid_release_signature');
  assert.equal(refusal(replay(keys(), previous, lines, await attest(unknown, r3.body))), 'invalid_history_signature');

  const invalidKeys = [
    [{ keys: [] }, /empty/],
    [[open.kid, open.public_key], /object/],
    [{ keys: [[open.kid, open.public_key]] }, /keys entry/],
    [{ keys: [closed, { ...open, kid: closed.kid }] }, /duplicate kid/],
    [{ keys: [closed, { ...closed, kid: open.kid }] }, /duplicate public key/],
    [{ keys: [closed], extra: true }, /extra/],
    [{ keys: [{ ...closed, extra: true }] }, /extra/],
    [{ keys: [{ ...closed, until: { ...closed.until, extra: true } }] }, /extra/],
    [{ keys: [{ ...closed, until: [2, r2.body.state_hash] }] }, /until/],
    [{ keys: [{ ...closed, until: { ...closed.until, release: 0 } }] }, /until\.release/],
    [{ keys: [{ ...closed, until: { ...closed.until, release: -1 } }] }, /until\.release/],
    [{ keys: [{ ...closed, until: { ...closed.until, state_hash: 'g'.repeat(64) } }] }, /until\.state_hash/],
    [{ keys: [{ ...closed, public_key: '0'.repeat(64) }] }, /public key/],
  ];
  for (const [invalid, detail] of invalidKeys) {
    const refusal = JSON.parse(replay(bytes(invalid))).refusal;
    assert.equal(refusal.class, 'invalid_release_public_key');
    assert.match(refusal.detail, detail);
  }
  assert.deepEqual(replay(bytes({ keys: [closed, { ...open, until: null }] })), expected);
  assert.deepEqual(replay(keys({ ...closed, until: { release: 2, state_hash: r2.body.state_hash.toUpperCase() } })), expected);
});

test('snapshot builders check every cutoff even when another key signed its release', async () => {
  const a = await testKey(43, 'test-a');
  const b = await testKey(44, 'test-b');
  const c = await testKey(45, 'test-c');
  const model = JSON.parse(models);
  const [genesis, after1] = publish_step(models, emptyIndex(), evidence, start - 2n);
  model.zeta.models.mini.name = 'At cutoff';
  const raw2 = bytes(model);
  const [second, after2] = publish_step(raw2, after1, evidence, start - 1n);
  model.zeta.models.mini.name = 'After cutoff';
  const raw3 = bytes(model);
  const [third] = publish_step(raw3, after2, evidence, start);

  const r1 = await signedRelease(a.sign, genesis, curation, Buffer.alloc(0), 1n, start - 1n, start - 2n);
  const r2 = await signedRelease(b.sign, second, curation, r1.env, 2n, start, start - 1n);
  const r3 = await signedRelease(b.sign, third, curation, r2.env, 3n, start + 1n, start);
  const history = bytes([{ file: 'base.json', sha256: sha256(releaseFixture('chain/base.json')) }]);
  const attest = async (signer, { release, state_hash }) => bytes(await signer.sign(
    history_attestation_signing_bytes(bytes({ release, state_hash, history: JSON.parse(history) }))));
  const h1 = await attest(a, r1.body);
  const h2 = await attest(b, r2.body);
  const h3 = await attest(b, r3.body);
  const snapshot = (raw, release, historySignature, keys) => Buffer.from(snapshot_bytes(raw, evidence,
    release.env, curation, bytes(release.signatures), history, historySignature, keys));
  const s1 = snapshot(models, r1, h1, a.publicKey);
  const s2 = snapshot(raw2, r2, h2, b.publicKey);
  const s3 = snapshot(raw3, r3, h3, b.publicKey);
  assert.equal(JSON.parse(s2).state.upstream.zeta.models.mini['model.name'], 'At cutoff');
  assert.equal(JSON.parse(s3).state.upstream.zeta.models.mini['model.name'], 'After cutoff');

  const until = { release: 2, state_hash: r2.body.state_hash };
  const closedA = { ...JSON.parse(a.publicKey), until };
  const closedC = { ...JSON.parse(c.publicKey), until };
  const keys = (...closed) => bytes({ keys: [JSON.parse(b.publicKey), ...closed] });
  const replay = (base, lines, historySignature, keyList) => Buffer.from(wasm.snapshot_bytes_from_previous(
    base, lines, history, historySignature, keyList));
  const lines = Buffer.concat([r2.wire, Buffer.from('\n'), r3.wire]);
  const checks = [
    [(keyList) => replay(s1, lines, h3, keyList), s3],
    [(keyList) => replay(s1, r2.wire, h2, keyList), s2],
    [(keyList) => replay(s2, r3.wire, h3, keyList), s3],
    [(keyList) => snapshot(raw2, r2, h2, keyList), s2],
    [(keyList) => Buffer.from(wasm.snapshot_bytes_from_state(snapshotState(s2), r2.env,
      bytes(r2.signatures), history, h2, keyList)), s2],
  ];
  const wrong = (key, release = 2) => ({ ...key, until: { release, state_hash: r1.body.state_hash } });
  for (const [build, expected] of checks) {
    assert.deepEqual(build(keys(closedA)), expected);
    assert.deepEqual(build(keys(closedA, closedC)), expected);
    for (const [keyList, kid] of [[keys(wrong(closedA), closedC), closedA.kid],
      [keys(closedA, wrong(closedC)), closedC.kid]]) {
      const { refusal } = JSON.parse(build(keyList));
      assert.equal(refusal?.class, 'checkpoint_mismatch', `wrong cutoff hash for ${kid}`);
      assert.ok(refusal.detail.includes(kid), refusal.detail);
    }
  }

  // Replay can only compare states in its input range, including the base snapshot.
  const beforeBase = { ...closedA, until: { release: 1, state_hash: r2.body.state_hash } };
  assert.deepEqual(replay(s2, r3.wire, h3, keys(beforeBase)), s3);
  assert.deepEqual(replay(s1, lines, h3, keys(wrong(closedA, 4))), s3);

  // An active signer on the final release cannot authorize a middle release
  // signed by a different key after its cutoff.
  const lateR2 = await signedRelease(a.sign, second, curation, r1.env, 2n, start, start - 1n);
  const lateLines = Buffer.concat([lateR2.wire, Buffer.from('\n'), r3.wire]);
  assert.deepEqual(replay(s1, lateLines, h3, keys(closedA)), s3);
  const closedAtGenesis = { ...closedA, until: { release: 1, state_hash: r1.body.state_hash } };
  const { refusal } = JSON.parse(replay(s1, lateLines, h3, keys(closedAtGenesis)));
  assert.equal(refusal?.class, 'signer_closed');
  assert.match(refusal.detail, /closed at release 1 and cannot sign release 2/);
});

test('continue from the cutoff of a compromised key, twice', async () => {
  const stolen = await testKey(43, 'stolen');
  const second = await testKey(44, 'second');
  const third = await testKey(45, 'third');
  const parse = (wire) => JSON.parse(Buffer.from(wire));
  const recoveryDay = '2026-11-21';
  const recoveryStart = start + 2n * 86400000n;

  // Three catalogs that differ, so every release changes something.
  const model = JSON.parse(models);
  const catalogs = ['First', 'Second', 'Third'].map((name) => {
    model.zeta.models.mini.name = name;
    return bytes(model);
  });
  const [genesis, after1] = publish_step(models, emptyIndex(), evidence, start - 2n);
  const imported = await signedRelease(stolen.sign, genesis, curation, Buffer.alloc(0), 1n, start - 1n, start - 2n);
  // Stand in for a long chain: the last good daily snapshot is release 1052.
  const body = { ...imported.body, release: 1052, parent: 1051 };
  const env = envelope_signing_bytes(bytes(body));
  const cutoff = { body, env, signatures: await stolen.sign(env) };

  const file = (name, content) => ({ file: name, sha256: sha256(content) });
  const history = [file('base.json', releaseFixture('chain/base.json')), file('days/2026-11-18.json', 'cutoff day')];
  const attest = async (signer, { release, state_hash }, files) => bytes(await signer.sign(
    history_attestation_signing_bytes(bytes({ release, state_hash, history: files }))));
  const cutoffSnapshot = Buffer.from(snapshot_bytes(models, evidence, cutoff.env, curation,
    bytes(cutoff.signatures), bytes(history), await attest(stolen, body, history), stolen.publicKey));
  assert.ok(parse(cutoffSnapshot).state, cutoffSnapshot.toString());

  const entry = (key, state, release) => ({ ...JSON.parse(key.publicKey), state,
    ...(release && { until: { release: release.body.release, state_hash: release.body.state_hash } }) });
  const list = (...keys) => bytes({ keys });
  const keys = list(entry(stolen, 'compromised', cutoff), entry(second, 'active'));

  // The index recovered at the cutoff is the base of the first new diff.
  const cutoffIndex = index_from_snapshot(cutoffSnapshot);
  assert.deepEqual(cutoffIndex, after1);
  const [summary1, index1] = publish_step(catalogs[0], cutoffIndex, evidence, recoveryStart);
  const jumpArgs = [summary1, curation, cutoff.env, 1061n, recoveryStart + 1n, recoveryStart];
  const jump = await signedRelease(second.sign, ...jumpArgs, keys);
  assert.deepEqual([jump.body.parent, jump.body.release], [1052, 1061]);
  const [summary2, index2] = publish_step(catalogs[1], index1, evidence, recoveryStart + 2n);
  const next = await signedRelease(second.sign, summary2, curation, jump.env, 1062n,
    recoveryStart + 3n, recoveryStart + 2n);
  const newline = Buffer.from('\n');
  const lines = Buffer.concat([jump.wire, newline, next.wire]);

  const dayFile = Buffer.from(history_day_bytes(Buffer.from(recoveryDay), lines));
  assert.deepEqual(parse(dayFile).releases.map((r) => r.envelope.release), [1061, 1062]);
  // The days with only dropped releases are not in the list.
  const history2 = [...history, file(`days/${recoveryDay}.json`, dayFile)];
  const replay = (base, releases, files, signature, keyList) => Buffer.from(wasm.snapshot_bytes_from_previous(
    base, releases, bytes(files), signature, keyList));
  const signature2 = await attest(second, next.body, history2);
  const recovered = replay(cutoffSnapshot, lines, history2, signature2, keys);
  assert.deepEqual(parse(recovered).envelope, next.body, recovered.toString());
  assert.deepEqual(index_from_snapshot(recovered), index2);
  let index = cutoffIndex;
  for (const { wire } of [jump, next]) index = index_apply_change(index, bytes(JSON.parse(wire).change));
  assert.deepEqual(index, index2);

  // A snapshot can end at the jump itself, by replay or from the catalog.
  const signature1 = await attest(second, jump.body, history2);
  const atJump = replay(cutoffSnapshot, jump.wire, history2, signature1, keys);
  const direct = (keyList) => Buffer.from(snapshot_bytes(catalogs[0], evidence, jump.env, curation,
    bytes(jump.signatures), bytes(history2), signature1, keyList));
  assert.deepEqual(direct(keys), atJump);
  assert.deepEqual(replay(atJump, next.wire, history2, signature2, keys), recovered);

  const refused = (wire, reason, detail) => {
    const { refusal } = parse(wire);
    assert.equal(refusal?.class, reason, Buffer.from(wire).toString().slice(0, 200));
    assert.match(refusal.detail, detail);
  };
  const open = entry(second, 'active');
  const { state: _, ...closed } = entry(stolen, 'retired', cutoff);
  const otherState = entry(stolen, 'compromised', { body: { release: 1052, state_hash: jump.body.state_hash } });
  const between = entry(third, 'compromised', { body: { release: 1055, state_hash: jump.body.state_hash } });
  for (const [keyList, reason, detail] of [
    [undefined, 'invalid_parent', /release 1061 cannot follow parent 1052 .* no compromised key/],
    [null, 'invalid_parent', /no compromised key/],
    [second.publicKey, 'invalid_parent', /no compromised key/],
    [list(entry(stolen, 'retired', cutoff), open), 'invalid_parent', /"stolen" closed at release 1052 but is not marked compromised/],
    [list(closed, open), 'invalid_parent', /not marked compromised/],
    [list(otherState, open), 'invalid_parent', /state hash/],
    [list(entry(stolen, 'compromised', cutoff), between, open), 'invalid_parent', /"third" at release 1055 lies between/],
    [bytes({ keys: [] }), 'invalid_release_public_key', /empty/],
    [new Uint8Array(), 'invalid_release_public_key', /object/],
  ]) refused(build_release(...jumpArgs, keyList), reason, detail);
  refused(direct(second.publicKey), 'invalid_parent', /no compromised key/);
  refused(replay(atJump, next.wire, history2, signature2, second.publicKey), 'invalid_parent', /release 1061/);
  refused(replay(cutoffSnapshot, lines, history2, signature2, list(entry(stolen, 'retired', cutoff), open)),
    'invalid_parent', /not marked compromised/);
  refused(replay(cutoffSnapshot, next.wire, history2, signature2, keys), 'invalid_parent',
    /release 1062 has parent 1061, but the last verified release is 1052/);
  refused(replay(recovered, jump.wire, history2, signature2, keys), 'invalid_parent',
    /release 1061 has parent 1052, but the last verified release is 1062/);
  const dropped = await signedRelease(stolen.sign, summary1, curation, cutoff.env, 1053n, recoveryStart + 1n, recoveryStart);
  refused(replay(cutoffSnapshot, dropped.wire, history2, signature2, keys), 'signer_closed', /1052/);

  // A closed key without a cutoff may not have signed anything.
  for (const state of ['retired', 'compromised']) {
    refused(replay(cutoffSnapshot, lines, history2, signature2, list(entry(stolen, state), open)), 'signer_closed', /release 1052/);
  }
  for (const [bad, detail] of [
    [entry(stolen, 'active', cutoff), /active, so it cannot have until/],
    [entry(stolen, 'revoked', cutoff), /unknown state "revoked"/],
    [entry(stolen, 1, cutoff), /string/],
  ]) refused(build_release(...jumpArgs, list(bad, open)), 'invalid_release_public_key', detail);

  // The second key is stolen as well, and the store continues from release 1062.
  const both = list(entry(stolen, 'compromised', cutoff), entry(second, 'compromised', next), entry(third, 'active'));
  const [summary3, index3] = publish_step(catalogs[2], index_from_snapshot(recovered), evidence, recoveryStart + 4n);
  const jump2 = await signedRelease(third.sign, summary3, curation, next.env, 1070n,
    recoveryStart + 5n, recoveryStart + 4n, both);
  // One day file can hold releases from both sides of a jump.
  const allLines = Buffer.concat([lines, newline, jump2.wire]);
  const day2 = Buffer.from(history_day_bytes(Buffer.from(recoveryDay), allLines));
  assert.deepEqual(parse(day2).releases.map((r) => r.envelope.release), [1061, 1062, 1070]);
  const history3 = [...history, file(`days/${recoveryDay}.json`, day2)];
  const signature3 = await attest(third, jump2.body, history3);
  const recoveredAgain = replay(recovered, jump2.wire, history3, signature3, both);
  assert.deepEqual(parse(recoveredAgain).envelope, jump2.body, recoveredAgain.toString());
  assert.deepEqual(replay(cutoffSnapshot, allLines, history3, signature3, both), recoveredAgain);
  assert.deepEqual(index_from_snapshot(recoveredAgain), index3);
});
