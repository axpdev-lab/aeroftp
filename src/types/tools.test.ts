// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { readFileSync, readdirSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { AGENT_TOOLS, isSafeTool, requestsNonAtomicReplace } from './tools';
import { buildToolRegistry, ToolExposure } from '../components/DevTools/aiChatToolRegistry';

describe('remote_edit allow_non_atomic', () => {
    it('is listed in the GUI tool schema as an optional boolean', () => {
        const tool = AGENT_TOOLS.find(t => t.name === 'remote_edit');
        const param = tool?.parameters.find(p => p.name === 'allow_non_atomic');
        expect(param).toBeDefined();
        expect(param?.type).toBe('boolean');
        expect(param?.required).toBe(false);
    });

    it('is requested only by a JSON true on remote_edit', () => {
        expect(requestsNonAtomicReplace({ toolName: 'remote_edit', args: { allow_non_atomic: true } })).toBe(true);
        expect(requestsNonAtomicReplace({ toolName: 'remote_edit', args: { allow_non_atomic: 'true' } })).toBe(false);
        expect(requestsNonAtomicReplace({ toolName: 'remote_edit', args: { allow_non_atomic: 1 } })).toBe(false);
        expect(requestsNonAtomicReplace({ toolName: 'remote_edit', args: {} })).toBe(false);
        expect(requestsNonAtomicReplace({ toolName: 'local_edit', args: { allow_non_atomic: true } })).toBe(false);
    });

    it('names in every description each provider whose replace sets the file aside', () => {
        const providers = 'src-tauri/src/providers';
        const setsAside = readdirSync(providers, { recursive: true, encoding: 'utf8' })
            .map(file => file.replace(/\\/g, '/'))
            .filter(file => file.endsWith('.rs') && file !== 'mod.rs')
            .filter(file => readFileSync(`${providers}/${file}`, 'utf8').includes('fn replace_sets_aside(&self)'))
            .map(file => file.replace(/(\/mod|_native|_cloud)?\.rs$/, ''))
            .sort();
        expect(setsAside).toContain('dosya');
        for (const [file, copies] of [
            ['src-tauri/src/ai_core/tools.rs', 3],
            ['src-tauri/src/mcp/tools.rs', 2],
            ['src/types/tools.ts', 1],
            ['docs/COMMAND-INVENTORY.json', 1],
            ['docs/CLI-GUIDE.md', 1],
        ] as const) {
            const lists = [...readFileSync(file, 'utf8').matchAll(/sets the previous file aside \(([^)]*)\)/g)];
            expect(lists.length, file).toBe(copies);
            for (const [, list] of lists) {
                const named = list.replace('MEGA through the native API', 'MEGA').toLowerCase().split(', ').sort();
                expect(named, `${file} names other providers than the code`).toEqual(setsAside);
            }
        }
    });
});


it('keeps workspace diagnostics out of safe auto-execution after tool discovery', () => {
    const registry = buildToolRegistry([], []);
    const exposure = new ToolExposure('turn', registry);
    const discovery = exposure.search('coding_diagnostics');
    expect(discovery.tools.find(tool => tool.name === 'coding_diagnostics')?.approval).toBe('medium');
    expect(isSafeTool('coding_diagnostics')).toBe(false);
    expect(isSafeTool('coding_diagnostics', registry.map(entry => entry.tool))).toBe(false);
    expect(isSafeTool('coding_search', registry.map(entry => entry.tool))).toBe(true);
});

it('offers in server_exec only the operations the backend accepts', () => {
    const tool = AGENT_TOOLS.find(t => t.name === 'server_exec')!;
    // The same list as the schema in src-tauri/src/ai_core/tools.rs.
    expect(tool.parameters.find(p => p.name === 'operation')?.enum).toEqual(['ls', 'cat', 'stat', 'find', 'df']);
    expect(tool.parameters.map(p => p.name)).toEqual(['server', 'operation', 'path', 'pattern']);
    // What it does not do is named with the tool that does it.
    for (const name of ['remote_download', 'remote_upload', 'remote_mkdir', 'remote_delete', 'remote_rename']) {
        expect(tool.description).toContain(name);
        expect(AGENT_TOOLS.find(t => t.name === name)?.parameters.some(p => p.name === 'server')).toBe(true);
    }
});
