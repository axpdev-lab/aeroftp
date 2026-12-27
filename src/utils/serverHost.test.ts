// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { serverHost, sshHost } from './serverHost';
import APP from '../App.tsx?raw';

describe('the host of a server field', () => {
    it('drops a port, bracketed or not', () => {
        expect(serverHost('example.com:2222')).toBe('example.com');
        expect(serverHost('192.0.2.1:22')).toBe('192.0.2.1');
        expect(serverHost('[2001:db8::1]:2222')).toBe('2001:db8::1');
        expect(serverHost('[::1]')).toBe('::1');
    });

    it('keeps a bare IPv6 address and a host with no port whole', () => {
        expect(serverHost('::1')).toBe('::1');
        expect(serverHost('2001:db8::1')).toBe('2001:db8::1');
        expect(serverHost('example.com')).toBe('example.com');
        expect(serverHost('')).toBe('');
    });

    it('is what App uses wherever it takes the host of a server', () => {
        expect(APP).not.toMatch(/\.split\(':'\)\[0\]/);
        expect(APP).toContain('host: sshHost(liveConnectionParams.server),');
    });

    it('keeps the brackets of an IPv6 address for SSH, which adds the port after it', () => {
        expect(sshHost('[::1]:2222')).toBe('[::1]');
        expect(sshHost('2001:db8::1')).toBe('[2001:db8::1]');
        expect(sshHost('example.com:2222')).toBe('example.com');
        expect(sshHost('192.0.2.1')).toBe('192.0.2.1');
    });
});
