// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

import { useRef } from 'react';
import type { ConnectionParams } from '../types';
import { followCleartextConsent } from '../utils/cleartextConsent';

interface ConsentedParams {
    /** A change made in the form: the cleartext consent stays with its server. */
    edit: (next: ConnectionParams) => void;
    /** Another connection in the form (a saved profile, a blank form): taken as it is. */
    load: (next: ConnectionParams) => void;
}

/**
 * The form's two ways to write its parameters. `edit` is for every field, so
 * no field that moves the address can carry an old consent to a new server.
 */
export function useCleartextConsent(
    params: ConnectionParams,
    onChange: (next: ConnectionParams) => void,
): ConsentedParams {
    const granted = useRef<string | undefined>(undefined);
    const last = useRef<ConnectionParams | undefined>(undefined);
    return {
        edit: (next) => {
            // Parameters this form did not write belong to another connection.
            const held = last.current === params ? granted.current : undefined;
            const followed = followCleartextConsent(params, next, held);
            granted.current = followed.granted;
            last.current = followed.params;
            onChange(followed.params);
        },
        load: (next) => {
            granted.current = undefined;
            last.current = undefined;
            onChange(next);
        },
    };
}
