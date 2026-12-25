// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { describe, expect, it } from 'vitest';
import { formatProviderError } from './aiChatUtils';

const hint = (error: string) => formatProviderError(error, key => key).split('\n\n')[1];

describe('the hint of a provider error', () => {
    it.each([
        'Invalid streamed tool JSON',
        'Invalid tool arguments JSON',
        'HTTP 400: tools.0.name: invalid characters',
    ])('does not blame the model for a tool call that is not valid: %s', error => {
        expect(hint(error)).toBe('ai.errorDefault');
    });

    it('adds nothing to the token limit, whose message says what to change', () => {
        const error = 'The reply reached its token limit while it was writing the call to local_write, so the call was not run. Raise Max Response Length in the AI settings, or ask for smaller steps.';
        expect(formatProviderError(error, key => key)).toBe(`**Error**: ${error}`);
    });

    it.each([
        'The connection closed before the reply was complete',
        'Stream ended before provider completion',
        'Responses stream ended before response.completed',
    ])('points at the connection for a reply that broke off: %s', error => {
        expect(hint(error)).toBe('ai.errorNetwork');
    });

    it.each([
        'This model does not support tools',
        'tools are not supported by this model',
        'tool use is not available for this model',
    ])('says that the model has no tools: %s', error => {
        expect(hint(error)).toBe('ai.errorToolUse');
    });
});
