// Reading a file from the folder rclone serves. rclone writes a file in place, so a read
// that meets a write finds it empty or cut off: read again until it is whole, for a
// bounded time.
import { readFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';
import { inflateRawSync } from 'node:zlib';

const EOCD = Buffer.from('PK\x05\x06', 'latin1');

/** Does the zip `bytes` hold its last record in full (22 bytes and its comment)? */
function zipEnds(bytes) {
    const at = bytes.lastIndexOf(EOCD);
    return at >= 0 && at + 22 <= bytes.length && at + 22 + bytes.readUInt16LE(at + 20) <= bytes.length;
}

/** Why `bytes` cannot be all of the file `rel`, by its kind, or null. */
export function cutOff(rel, bytes) {
    if (bytes.length === 0) return 'empty';
    try {
        if (/\.(json|mokuro)$/i.test(rel)) JSON.parse(bytes.toString('utf8').replace(/^\uFEFF/, ''));
        if (/\.events$/i.test(rel)) inflateRawSync(bytes);
    } catch (e) {
        return e.message;
    }
    if (/\.cbz$/i.test(rel) && !zipEnds(bytes)) return 'no end of the zip directory';
    return null;
}

/**
 * The bytes of `file` (named `rel` in what this throws) once they are whole, or null
 * when there is no such file. One that is still empty or cut off after `within` ms is
 * an error: a file left half-written is a finding, not something to wait out.
 */
export async function readWhole(file, rel, { within = 5000, every = 50, read = readFileSync } = {}) {
    const end = Date.now() + within;
    for (;;) {
        let bytes;
        try {
            bytes = read(file);
        } catch (e) {
            if (e.code === 'ENOENT') return null;
            throw e;
        }
        const why = cutOff(rel, bytes);
        if (!why) return bytes;
        if (Date.now() >= end) {
            throw new Error(`${rel} is not whole after ${within} ms: ${bytes.length} bytes (${why})`);
        }
        await sleep(every);
    }
}
