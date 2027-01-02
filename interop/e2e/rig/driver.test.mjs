// The driver hands each call to the reader once: `node --test e2e/rig/` in interop/.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { driver } from './driver.mjs';

const ID = '00000000-0000-4000-8000-000000000000';
const notOnDevice = () => new Error(`page.evaluate: Error: No volume ${ID} on this device\n    at Object.je`);

/**
 * A page whose `__mokuroInterop` answers each call with the next of `answers` (an
 * Error is thrown), and the calls it got as `[method, args]`.
 */
function fakePage(answers) {
    const calls = [];
    return {
        calls,
        evaluate: async (_fn, [name, args]) => {
            calls.push([name, args]);
            const answer = answers.shift();
            if (answer instanceof Error) throw answer;
            return answer;
        },
    };
}

test('a call the reader refuses is the spec\'s at once: no method is asked twice', async () => {
    const methods = [
        'open',
        'pendingOcr',
        'setPage',
        'renameVolume',
        'deleteVolume',
        'editFirstBlock',
        'publishCurated',
        'selectLayer',
    ];
    for (const method of methods) {
        const page = fakePage([notOnDevice(), 'done']);
        await assert.rejects(driver(page)[method](ID), /on this device/);
        assert.deepEqual(page.calls, [[method, [ID]]], method);
    }
});

test('an answer is handed back as the reader gave it', async () => {
    const page = fakePage([{ id: ID }]);
    assert.deepEqual(await driver(page).open(ID), { id: ID });
    assert.deepEqual(page.calls, [['open', [ID]]]);
});
