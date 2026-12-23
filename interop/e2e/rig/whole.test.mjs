// Reading a file rclone may be writing: `node --test e2e/rig/` in interop/.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { deflateRawSync } from 'node:zlib';
import { cutOff, readWhole } from './whole.mjs';

const JSON_FILE = Buffer.from('\uFEFF{"positions":{"v":[1,2]}}');
const EVENTS = deflateRawSync(Buffer.from('{"events":[1,2,3]}'));
const ZIP = Buffer.concat([Buffer.from('PK\x03\x04 pages PK\x05\x06', 'latin1'), Buffer.alloc(18)]);

/** Reads that find each of `states` in turn, the last one for ever. */
function reads(...states) {
    const read = () => {
        const s = states[Math.min(read.count++, states.length - 1)];
        if (s instanceof Error) throw s;
        return s;
    };
    read.count = 0;
    return read;
}

test('a file is whole by its kind, and no proper start of it is', () => {
    for (const [rel, whole] of [
        ['positions.json', JSON_FILE],
        ['S/v.edit.mokuro', JSON_FILE],
        ['history/d/2026-01.events', EVENTS],
        ['S/v.cbz', ZIP],
    ]) {
        assert.equal(cutOff(rel, whole), null, rel);
        for (const part of [0, 1, whole.length >> 1]) {
            assert.ok(cutOff(rel, whole.subarray(0, part)), `${rel}, ${part} bytes`);
        }
    }
    // A kind it does not know: anything but empty.
    assert.equal(cutOff('S/v.webp', Buffer.from('x')), null);
    assert.equal(cutOff('S/v.webp', Buffer.alloc(0)), 'empty');
});

test('an empty and a cut-off read are read again until the file is whole', async () => {
    const read = reads(Buffer.alloc(0), JSON_FILE.subarray(0, 9), JSON_FILE);
    assert.equal(await readWhole('f', 'positions.json', { every: 1, read }), JSON_FILE);
    assert.equal(read.count, 3);
});

test('a missing file is null at once; another error is thrown', async () => {
    const gone = reads(Object.assign(new Error('gone'), { code: 'ENOENT' }));
    assert.equal(await readWhole('f', 'positions.json', { read: gone }), null);
    assert.equal(gone.count, 1);
    const denied = reads(Object.assign(new Error('denied'), { code: 'EACCES' }));
    await assert.rejects(readWhole('f', 'positions.json', { read: denied }), /denied/);
});

test('a file that never becomes whole fails, named, with its size', async () => {
    const read = reads(JSON_FILE.subarray(0, 9));
    await assert.rejects(
        readWhole('f', 'positions.json', { within: 20, every: 1, read }),
        /^Error: positions\.json is not whole after 20 ms: 9 bytes \(.+\)$/,
    );
    assert.ok(read.count > 1);
});
