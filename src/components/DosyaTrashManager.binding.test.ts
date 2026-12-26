// SPDX-License-Identifier: GPL-3.0-or-later
import { describe, expect, it } from 'vitest';

const sources = import.meta.glob('../App.tsx', {
    query: '?raw',
    import: 'default',
    eager: true,
}) as Record<string, string>;

/**
 * The Dosya trash manager restores and deletes on the active provider. A
 * session switch while it is open would point its buttons at the other
 * connection: it is shown only on the session it was opened on, and its
 * commands carry the connection generation it was opened on, which the
 * backend re-checks under the provider lock (a session switched back to that
 * is still reconnecting, or another sessionless connection, has another).
 */
describe('Dosya trash manager session binding', () => {
    const src = Object.values(sources)[0] ?? '';

    it('records the session and the connection generation on open and renders only on that session', () => {
        expect(src).toMatch(/dosya:\s*async\s*\(\)\s*=>\s*\{[\s\S]{0,600}if \(!backendServesLiveTab\(\)\) \{ notServing\(\); return; \}[\s\S]{0,400}const target = snapshotQueuedTarget\(\);\s*const sessionId = activeSessionId;\s*const seq = \+\+dosyaTrashOpenSeqRef\.current;/);
        expect(src).toMatch(/if \(seq !== dosyaTrashOpenSeqRef\.current\) return;\s*(?:\/\/[^\n]*\n\s*)*if \(queuedTargetProblem\(target\)\) \{ notServing\(\); return; \}\s*setDosyaTrashOwner\(\{ sessionId, generation \}\);\s*setShowDosyaTrash\(true\);/);
        expect(src).toMatch(/generation = await invoke<number>\('provider_connection_generation'\);[\s\S]{0,500}setDosyaTrashOwner\(\{ sessionId, generation \}\);\s*setShowDosyaTrash\(true\);/);
        expect(src).toMatch(/\{showDosyaTrash && dosyaTrashOwner && dosyaTrashOwner\.sessionId === activeSessionId && \(\s*<DosyaTrashManager\s+key=\{dosyaTrashOwner\.generation\}\s+generation=\{dosyaTrashOwner\.generation\}/);
    });
});
