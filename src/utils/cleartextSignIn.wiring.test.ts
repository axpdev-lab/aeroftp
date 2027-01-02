// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { parseAst, transformWithOxc } from 'vite';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import APP from '../App.tsx?raw';
import type { ConnectionParams, ServerProfile } from '../types';
import { profileWithCleartextConsent, unansweredCleartextHost, withCleartextConsent } from './cleartextConsent';

/**
 * A connect that would send the password over plain HTTP to another machine
 * asks first, in every connect path, while the connection it replaces is still
 * live. The backend refuses it otherwise, so a path that skips the question
 * leaves a saved profile that stopped connecting with no way to answer.
 */
const start = APP.indexOf('const acceptCleartextSignIn = async');
const end = APP.indexOf('const handleHostKeyAccept = async', start);
if (start < 0 || end < 0) throw new Error('Missing acceptCleartextSignIn');
const { code } = await transformWithOxc(APP.slice(start, end), 'cleartext-sign-in.ts');

type Dialog = { message: string; confirmColor: string; onConfirm: () => void; onCancel: () => void } | null;
type Scope = { onCancel: (cancel: () => void) => () => void; assert: () => void };

let dialog: Dialog;
let stored: ServerProfile;
const merge = vi.fn();
const question: { current: (() => void) | null } = { current: null };

/** A profile as it was stored before the consent existed. */
const saved = { id: 'p1', name: 'Lab', protocol: 'swift', host: 'http://keystone.lan:5000/v2.0', port: 443, username: 'u', options: { bucket: 'b' } } as ServerProfile;
const params = (): ConnectionParams => ({
    protocol: 'swift', server: saved.host, username: 'u', password: 'p', savedServerId: 'p1', options: { ...saved.options },
});

const accept = (value: ConnectionParams, scope?: Scope): Promise<ConnectionParams | null> => {
    const context = {
        unansweredCleartextHost, withCleartextConsent, profileWithCleartextConsent, mergeSavedServerProfile: merge,
        setConfirmDialog: (next: Dialog) => { dialog = next; }, endCleartextQuestionRef: question,
        t: (key: string, values?: object) => `${key} ${JSON.stringify(values ?? {})}`, logger: { warn: vi.fn() },
    };
    return new Function(...Object.keys(context), `${code}; return acceptCleartextSignIn;`)(...Object.values(context))(value, scope);
};

beforeEach(() => {
    dialog = null;
    question.current = null;
    stored = saved;
    merge.mockReset().mockImplementation(async (_id: string, update: (p: ServerProfile) => ServerProfile) => { stored = update(stored); });
});

describe('a saved profile with an http sign-in from before the consent', () => {
    it('is asked once: the answer is kept and the connect goes on', async () => {
        const pending = accept(params());
        expect(dialog?.message).toContain('keystone.lan:5000');
        expect(dialog?.confirmColor).toBe('orange');
        dialog!.onConfirm();
        const accepted = await pending;
        expect(accepted?.options).toEqual({ bucket: 'b', allowCleartextAuth: true });
        expect(stored.options).toEqual({ bucket: 'b', allowCleartextAuth: true });
        expect(dialog).toBeNull();

        const again = { ...params(), options: stored.options };
        expect(await accept(again)).toBe(again);
        expect(dialog).toBeNull();
    });

    it('declined, it does not connect and the profile stays as it was', async () => {
        const pending = accept(params());
        dialog!.onCancel();
        expect(await pending).toBeNull();
        expect(merge).not.toHaveBeenCalled();
        expect(dialog).toBeNull();
    });

    it('whose address changed while the question was open keeps no consent', async () => {
        const pending = accept(params());
        stored = { ...saved, host: 'http://other.lan:5000' };
        dialog!.onConfirm();
        await pending;
        expect(stored.options).toEqual({ bucket: 'b' });
    });

    it('still connects when the answer cannot be saved', async () => {
        merge.mockRejectedValue(new Error('STORE_NOT_READY'));
        const pending = accept(params());
        dialog!.onConfirm();
        expect((await pending)?.options?.allowCleartextAuth).toBe(true);
    });

    it('closes the question when the request behind it is stopped', async () => {
        let cancel: () => void = () => undefined;
        const pending = accept(params(), { onCancel: (fn) => { cancel = fn; return () => undefined; }, assert: () => undefined });
        cancel();
        expect(await pending).toBeNull();
        expect(dialog).toBeNull();
    });
});

it('a second connect that asks ends the first question, and both get an answer', async () => {
    const first = accept(params());
    const second = accept({ ...params(), server: 'http://other.lan:5000' });
    expect(await first).toBeNull();
    expect(dialog?.message).toContain('other.lan:5000');
    dialog!.onConfirm();
    expect((await second)?.options?.allowCleartextAuth).toBe(true);
    expect(dialog).toBeNull();
});

it('asks nothing of a connection that sends no password in clear', async () => {
    for (const server of ['https://keystone.lan:5000', 'http://127.0.0.1:5000']) {
        const same = { ...params(), server };
        expect(await accept(same)).toBe(same);
    }
    expect(dialog).toBeNull();
});

it('asks an S3 profile the same way, and keeps the answer under its own option', async () => {
    const minio = { ...saved, protocol: 's3', host: '', port: 9000, options: { bucket: 'b', endpoint: 'http://minio.lan' } } as ServerProfile;
    stored = minio;
    const pending = accept({ ...params(), protocol: 's3', server: '', port: 9000, options: { ...minio.options } });
    expect(dialog?.message).toContain('minio.lan:9000');
    dialog!.onConfirm();
    const answered = { bucket: 'b', endpoint: 'http://minio.lan', allowCleartextEndpoint: true };
    expect((await pending)?.options).toEqual(answered);
    expect(stored.options).toEqual(answered);
});

it('a Quick Connect with no saved profile writes none', async () => {
    const pending = accept({ ...params(), savedServerId: undefined });
    dialog!.onConfirm();
    expect((await pending)?.options?.allowCleartextAuth).toBe(true);
    expect(merge).not.toHaveBeenCalled();
});

type Node = { type: string; start: number; end: number; [key: string]: unknown };
const isNode = (value: unknown): value is Node => !!value && typeof value === 'object' && typeof (value as Node).type === 'string';

/** Every `runConnect('provider_connect', ...)`, with the source of the function around it up to the call. */
function connects(source: string): string[] {
    const found: string[] = [];
    const visit = (node: Node, scope: number) => {
        const named = node.type === 'VariableDeclarator' && isNode(node.init) && /Function|Call/.test(node.init.type)
            && /^\s*(async|useCallback|useLatestCallback)/.test(source.slice(node.init.start, node.init.start + 20));
        const handler = node.type === 'JSXAttribute';
        const next = named || handler ? node.start : scope;
        if (node.type === 'CallExpression' && (node.callee as unknown as { name?: string }).name === 'runConnect'
            && (node.arguments as Array<Node & { value?: unknown }>)[0]?.value === 'provider_connect') {
            found.push(source.slice(next, node.start));
        }
        for (const value of Object.values(node)) {
            if (Array.isArray(value)) value.filter(isNode).forEach(child => visit(child, next));
            else if (isNode(value)) visit(value, next);
        }
    };
    visit(parseAst(source, { lang: 'tsx' }, 'App.tsx') as unknown as Node, 0);
    return found;
}

it('every connect path asks, and before it ends the connection in place', () => {
    // A GitHub branch switch reconnects to GitHub only.
    const paths = connects(APP).filter(path => !path.startsWith('switchGitHubBranch'));
    expect(paths.length).toBeGreaterThanOrEqual(4);
    for (const path of paths) {
        const asked = path.lastIndexOf('acceptCleartextSignIn(');
        expect(asked, path.slice(0, 80)).toBeGreaterThan(-1);
        const ended = Math.max(path.lastIndexOf("invoke('provider_disconnect')"), path.lastIndexOf('await endCurrentConnection()'));
        expect(asked, path.slice(0, 80)).toBeLessThan(ended);
    }
});
